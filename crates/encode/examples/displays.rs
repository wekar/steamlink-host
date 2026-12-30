fn main() {
    for d in steamlink_encode::displays::list() {
        println!("{d:?}");
    }
}
