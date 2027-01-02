//! Embeds the multi-resolution Windows `.ico` icon (resource ID 1) and version metadata into
//! `tavle-ui.exe` so Windows Explorer, Alt-Tab, and the taskbar display the Tavle icon.

fn main() {
    println!("cargo:rerun-if-changed=assets/tavle.rc");
    println!("cargo:rerun-if-changed=assets/tavle.ico");
    println!("cargo:rerun-if-changed=assets/tavle-dark.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile(
            "assets/tavle.rc",
            embed_resource::ParamsIncludeDirs(["assets"]),
        )
        .manifest_optional()
        .expect("failed to compile Windows icon resource assets/tavle.rc");
    }
}
