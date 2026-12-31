//! Forward error correction for unreliable data, as the box decodes it.
//!
//! A message is cut into `k` equal data shards; `m` parity shards are added
//! with a Cauchy Reed-Solomon code over GF(2^8) (polynomial 0x11d), parity
//! row `r`, data column `c` coefficient = `1 / ((c + m) ^ r)`. The box rebuilds
//! the message from any `k` of the `k + m` shards, so a few lost packets no
//! longer cost a frame.
//!
//! Each shard travels in a type-11 packet: header bytes 5-6 = shard index,
//! 7-8 = block id (one per message, per channel); payload =
//! `[u32 message length][u16 shard size][u16 parity count][shard]`.

use std::sync::OnceLock;

struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf() -> &'static Gf {
    static GF: OnceLock<Gf> = OnceLock::new();
    GF.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        Gf { exp, log }
    })
}

pub fn mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let g = gf();
    g.exp[g.log[a as usize] as usize + g.log[b as usize] as usize]
}

pub fn inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    let g = gf();
    g.exp[255 - g.log[a as usize] as usize]
}

/// Cauchy coefficient of data shard `c` in parity shard `r` (`m` parity shards).
fn coef(r: usize, c: usize, m: usize) -> u8 {
    inv(((c + m) ^ r) as u8)
}

/// `p ^= k * d`, byte by byte in the field: the products of a byte's low and
/// high half are looked up and added.
fn mul_add(p: &mut [u8], d: &[u8], k: u8) {
    let lo: [u8; 16] = std::array::from_fn(|i| mul(k, i as u8));
    let hi: [u8; 16] = std::array::from_fn(|i| mul(k, (i as u8) << 4));
    let n = p.len().min(d.len());
    let (p, d) = (&mut p[..n], &d[..n]);
    #[allow(unused_mut)]
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 was just detected.
        done = unsafe { mul_add_avx2(p, d, &lo, &hi) };
    }
    for (x, &y) in p[done..].iter_mut().zip(&d[done..]) {
        *x ^= lo[(y & 15) as usize] ^ hi[(y >> 4) as usize];
    }
}

/// 32 bytes at a time; returns how many bytes were done.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn mul_add_avx2(p: &mut [u8], d: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> usize {
    use std::arch::x86_64::*;
    let blocks = p.len().min(d.len()) / 32;
    // SAFETY: every load and store stays inside `blocks * 32` bytes of both
    // slices, or inside the 16-byte tables; all are unaligned operations.
    unsafe {
        let lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(lo.as_ptr().cast()));
        let hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(hi.as_ptr().cast()));
        let low_half = _mm256_set1_epi8(15);
        for i in 0..blocks {
            let y = _mm256_loadu_si256(d.as_ptr().add(i * 32).cast());
            let at = p.as_mut_ptr().add(i * 32);
            let l = _mm256_shuffle_epi8(lo, _mm256_and_si256(y, low_half));
            let h = _mm256_shuffle_epi8(hi, _mm256_and_si256(_mm256_srli_epi16::<4>(y), low_half));
            let x = _mm256_loadu_si256(at.cast());
            _mm256_storeu_si256(at.cast(), _mm256_xor_si256(x, _mm256_xor_si256(l, h)));
        }
    }
    blocks * 32
}

/// Parity shards for `data` (all the same length).
pub fn encode(data: &[Vec<u8>], m: usize) -> Vec<Vec<u8>> {
    let len = data.first().map_or(0, Vec::len);
    (0..m)
        .map(|r| {
            let mut p = vec![0u8; len];
            for (c, d) in data.iter().enumerate() {
                let k = coef(r, c, m);
                mul_add(&mut p, d, k);
            }
            p
        })
        .collect()
}

/// How the box's sender sizes the shards for an MTU and a message.
pub fn shard_size(mtu: usize, message_len: usize) -> usize {
    let max = (mtu - 25) & !15;
    let fit = (message_len + 13 + 10) & !15;
    max.min(fit)
}

/// Split `message` into shards and add `percent`% parity (rounded up). Returns
/// `(shard size, data shard count, shards)`, or `None` if the block would
/// need more than 255 shards.
pub fn make_block(message: &[u8], mtu: usize, percent: u32) -> Option<(usize, usize, Vec<Vec<u8>>)> {
    let size = shard_size(mtu, message.len());
    let k = message.len().div_ceil(size).max(1);
    let mut m = (percent as usize * k).div_ceil(100);
    if k + m >= 256 {
        m = 0;
    }
    if k >= 256 {
        return None;
    }
    let mut shards: Vec<Vec<u8>> = message.chunks(size).map(|c| {
        let mut s = c.to_vec();
        s.resize(size, 0);
        s
    }).collect();
    if shards.is_empty() {
        shards.push(vec![0; size]);
    }
    let parity = encode(&shards, m);
    shards.extend(parity);
    Some((size, k, shards))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_matches_the_box_tables() {
        // Inverses in GF(2^8) with polynomial 0x11d: inv(1) = 1, inv(2) = 0x8e.
        assert_eq!(inv(1), 1);
        assert_eq!(inv(2), 0x8e);
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1);
        }
    }

    #[test]
    fn fast_multiply_matches_the_field() {
        let d: Vec<u8> = (0..1264u32 + 7).map(|i| (i * 31 + i / 5) as u8).collect();
        for k in 0..=255u8 {
            let mut p: Vec<u8> = (0..d.len()).map(|i| (i * 13) as u8).collect();
            let want: Vec<u8> = p.iter().zip(&d).map(|(x, y)| x ^ mul(k, *y)).collect();
            mul_add(&mut p, &d, k);
            assert_eq!(p, want, "k = {k}");
        }
    }

    /// Recover the data from any k shards by solving the linear system, like the box does.
    fn recover(shards: &[Option<Vec<u8>>], k: usize, m: usize) -> Vec<Vec<u8>> {
        let len = shards.iter().flatten().next().unwrap().len();
        // Rows: for each available shard, its coefficients over the k data shards.
        let mut rows: Vec<(Vec<u8>, Vec<u8>)> = shards
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s)))
            .take(k)
            .map(|(i, s)| {
                let coeffs = if i < k {
                    (0..k).map(|c| (c == i) as u8).collect()
                } else {
                    (0..k).map(|c| coef(i - k, c, m)).collect()
                };
                (coeffs, s.clone())
            })
            .collect();
        // Gauss-Jordan elimination.
        for col in 0..k {
            let p = (col..k).find(|&r| rows[r].0[col] != 0).expect("solvable");
            rows.swap(col, p);
            let f = inv(rows[col].0[col]);
            rows[col].0.iter_mut().for_each(|x| *x = mul(*x, f));
            rows[col].1.iter_mut().for_each(|x| *x = mul(*x, f));
            for r in 0..k {
                if r != col && rows[r].0[col] != 0 {
                    let g = rows[r].0[col];
                    let (a, b) = (rows[col].0.clone(), rows[col].1.clone());
                    rows[r].0.iter_mut().zip(&a).for_each(|(x, y)| *x ^= mul(g, *y));
                    rows[r].1.iter_mut().zip(&b).for_each(|(x, y)| *x ^= mul(g, *y));
                }
            }
        }
        assert!(rows.iter().all(|r| r.1.len() == len));
        rows.into_iter().map(|r| r.1).collect()
    }

    #[test]
    fn any_k_shards_rebuild_the_message() {
        let msg: Vec<u8> = (0..20_000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let (size, k, shards) = make_block(&msg, 1300, 20).unwrap();
        let m = shards.len() - k;
        assert_eq!(size, (1300 - 25) & !15);
        assert_eq!(m, (20 * k).div_ceil(100));
        // Lose the first m data shards.
        let got: Vec<Option<Vec<u8>>> = shards.iter().enumerate().map(|(i, s)| (i >= m).then(|| s.clone())).collect();
        let data = recover(&got, k, m);
        let rebuilt: Vec<u8> = data.concat();
        assert_eq!(&rebuilt[..msg.len()], &msg[..]);
    }
}
