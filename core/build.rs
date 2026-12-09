#[cfg(windows)]
fn windows_icon() {
    // the duck as the program's icon; a failure here must never stop the build
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "EvilDuckClip");
    res.set("FileDescription", "EvilDuckClip");
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed the icon: {e}");
    }
    println!("cargo:rerun-if-changed=assets/icon.ico");
}

fn main() {
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target == "windows" {
        #[cfg(windows)]
        windows_icon();
        return;
    }
    if target != "linux" {
        return;
    }
    let pw = pkg_config::Config::new().probe("libpipewire-0.3").expect("libpipewire-0.3 dev files");
    let gio = pkg_config::Config::new().probe("gio-unix-2.0").expect("gio-unix-2.0 dev files");
    let mut b = cc::Build::new();
    for p in pw.include_paths.iter().chain(gio.include_paths.iter()) {
        b.include(p);
    }
    b.file("csrc/pwcap_linux.c").file("csrc/gs_linux.c").flag("-Wno-deprecated-declarations").flag("-Wno-unused-parameter").opt_level(2).compile("edcc");
    println!("cargo:rerun-if-changed=csrc");
}
