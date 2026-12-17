// The daemon dlopens "libevdi.so.1" (falls back to "libevdi.so.0"): give the cdylib that soname.
fn main() {
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libevdi.so.1");
}
