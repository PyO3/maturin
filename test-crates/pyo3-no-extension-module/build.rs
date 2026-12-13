fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let config = pyo3_build_config::get();
    if let Some(lib_name) = config.lib_name() {
        let link_model = if config.shared() { "" } else { "static=" };
        println!("cargo:rustc-link-lib={link_model}{lib_name}");
    }
    if let Some(lib_dir) = config.lib_dir() {
        println!("cargo:rustc-link-search=native={lib_dir}");
    }
}
