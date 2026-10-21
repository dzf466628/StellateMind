fn main() {
    // 桌面分发：把零构建前端（index.html / vendor）复制到 desktop-dist/，
    // 作为 tauri.conf.json 的 frontendDist 打进二进制。
    // 每次构建都刷新，保证 exe 里永远是源码目录的最新版本。
    use std::fs;
    use std::path::PathBuf;

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().expect("src-tauri 必须在项目根下");
    let dist = root.join("desktop-dist");

    // 前端文件在 src-tauri 包之外，必须显式声明依赖，否则它们变化时
    // cargo 不会重跑 build.rs，desktop-dist 会一直是旧版
    println!("cargo:rerun-if-changed=../index.html");
    println!("cargo:rerun-if-changed=../vendor/three.min.js");
    println!("cargo:rerun-if-changed=../vendor/xlsx.full.min.js");
    println!("cargo:rerun-if-changed=../vendor/jszip.min.js");
    println!("cargo:rerun-if-changed=../vendor/app-icon.png");

    fs::create_dir_all(dist.join("vendor")).expect("创建 desktop-dist/vendor 失败");

    for file in ["index.html"] {
        fs::copy(root.join(file), dist.join(file)).unwrap_or_else(|e| {
            panic!("复制 {file} 失败: {e}（请在项目根目录构建）")
        });
    }
    fs::copy(root.join("vendor/three.min.js"), dist.join("vendor/three.min.js"))
        .expect("复制 vendor/three.min.js 失败");
    // 聊天框拖附件：xlsx 解析 + docx 解压（jszip）
    fs::copy(root.join("vendor/xlsx.full.min.js"), dist.join("vendor/xlsx.full.min.js"))
        .expect("复制 vendor/xlsx.full.min.js 失败");
    fs::copy(root.join("vendor/jszip.min.js"), dist.join("vendor/jszip.min.js"))
        .expect("复制 vendor/jszip.min.js 失败");
    // 「关于」卡片的应用图标
    fs::copy(root.join("vendor/app-icon.png"), dist.join("vendor/app-icon.png"))
        .expect("复制 vendor/app-icon.png 失败");
    // 顶栏 logo / favicon / apple-touch-icon（新前端引用 3 处）
    fs::copy(root.join("StellateMind.png"), dist.join("StellateMind.png"))
        .expect("复制 StellateMind.png 失败");

    tauri_build::build();
}
