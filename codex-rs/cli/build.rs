#[path = "../build-info/stamp.rs"]
mod stamp;

fn main() {
    stamp::stamp_loose_binary();

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-ObjC");
    }
}
