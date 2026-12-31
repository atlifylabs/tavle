//! Embeds the multi-resolution Windows `.ico` icon (resource ID 1) and version metadata into
//! `atlify-board-ui.exe` so Windows Explorer, Alt-Tab, and the taskbar display the atlify-board icon.

fn main() {
    println!("cargo:rerun-if-changed=assets/atlify-board.rc");
    println!("cargo:rerun-if-changed=assets/atlify-board.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile(
            "assets/atlify-board.rc",
            embed_resource::ParamsIncludeDirs(["assets"]),
        )
        .manifest_optional()
        .expect("failed to compile Windows icon resource assets/atlify-board.rc");
    }
}
