#[path = "../build-info/stamp.rs"]
mod stamp;

fn main() {
    stamp::stamp_loose_binary();
}
