fn main() {
    // `tauri::test` 的 mock app 经 tao 静态导入 comctl32 的 TaskDialogIndirect。该导出只在
    // Common-Controls v6（需应用清单）里存在；测试二进制默认没有清单，Windows 会加载
    // comctl32 5.82 并在启动时以 STATUS_ENTRYPOINT_NOT_FOUND 退出。只给测试目标嵌入清单。
    //
    // 两条路线按**目标环境**分流（不能只看 `cfg(windows)`）：
    // - msvc：`/MANIFEST:EMBED` 与 `/MANIFESTINPUT:` 是 link.exe 专有参数，直接传；
    // - gnu ：ld 不认上述参数（会把它们当输入文件名），必须先经 `windres` 把清单编成
    //   资源对象再作为链接输入。本仓库本地开发默认走 gnu 路线（见 `mise.toml` 的 rust
    //   task 与 `scripts/rust-gnu-env.ts`），少了这条 `cargo test -p mode-tauri` 要么
    //   链接失败、要么链接成功但运行时 STATUS_ENTRYPOINT_NOT_FOUND。
    //
    // 用 `cfg!` 宏而不是 `#[cfg]` 属性：前者能参与 `&&` 布尔表达式，编译期即折叠。
    let manifest_xml = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("test-manifest.xml");
    if cfg!(windows) && cfg!(target_env = "msvc") {
        println!("cargo:rerun-if-changed=test-manifest.xml");
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTINPUT:{}",
            manifest_xml.display()
        );
    } else if cfg!(windows) && cfg!(target_env = "gnu") {
        println!("cargo:rerun-if-changed=test-manifest.xml");
        embed_manifest_via_windres(&manifest_xml);
    }
    tauri_build::build();
}

/// gnu 目标的清单嵌入：写 `.rc` → `windres` 编成 `.o` → 作为测试链接输入。
///
/// 产物落在 `OUT_DIR`（cargo 保证可写且按包隔离），不污染源码树。
#[cfg(windows)]
fn embed_manifest_via_windres(manifest_xml: &std::path::Path) {
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("test-manifest.rc");
    let obj_path = out_dir.join("test-manifest.o");
    // `1` 是资源 id；`24`（RT_MANIFEST）与类型 1（CREATEPROCESS_MANIFEST_RESOURCE_ID）
    // 是 Windows 加载器找进程清单的固定位置，不能改。
    //
    // 路径必须转成正斜杠：`.rc` 由 windres 自己解析，反斜杠会被当转义序列
    // （`\t` 变成制表符、`\p` 直接报 unrecognized escape），Windows 路径必然踩到。
    let manifest_for_rc = manifest_xml.display().to_string().replace('\\', "/");
    std::fs::write(&rc_path, format!("1 24 \"{manifest_for_rc}\"\n")).expect("写入 test-manifest.rc");
    // 用 CARGO_CFG_* 定位与当前目标匹配的 windres：交叉编译时 PATH 上的未必是目标 ABI。
    let windres = std::env::var("WINDRES")
        .or_else(|_| std::env::var("CARGO_TARGET_X86_64_PC_WINDOWS_GNU_WINDRES"))
        .unwrap_or_else(|_| "windres".to_string());
    let status = std::process::Command::new(&windres)
        .arg("-i")
        .arg(&rc_path)
        .arg("-o")
        .arg(&obj_path)
        .status()
        .unwrap_or_else(|error| panic!("无法执行 windres（{windres}）：{error}"));
    assert!(status.success(), "windres 编译清单失败：{rc_path:?}");
    // 用 `rustc-link-arg`（不是 `-tests`）：实测 `cargo:rustc-link-arg-tests` 对
    // `--test` 形态的 lib 单测二进制不生效——链接命令里根本没有对应的 `-C link-arg`，
    // 结果是编译链接都过、运行时 STATUS_ENTRYPOINT_NOT_FOUND。`rustc-link-arg` 覆盖
    // 全部目标；对 release 二进制多嵌一份 Common-Controls v6 清单也无害（msvc 路线的
    // Tauri 构建本来就会嵌），且能让 gnu 产物与 msvc 产物行为一致。
    println!("cargo:rustc-link-arg={}", obj_path.display());
}

/// 非 Windows 目标不需要清单，保持空实现。
#[cfg(not(windows))]
fn embed_manifest_via_windres(_manifest_xml: &std::path::Path) {}
