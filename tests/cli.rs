// 测试目录名带单调计数：只用 PID 时，PID 回收/同进程多用例会撞到上次残留的目录。
static TC_TEST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn tc_test_tag() -> String {
    let n = TC_TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{}", std::process::id(), n)
}

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tc"))
}

const NAMES: &[&str] = &[
    "version", "identity", "send", "dests", "history", "diag", "resend", "recv", "daemon",
    "discover", "queue", "flush", "trust", "update",
];

#[test]
fn help_json_exposes_full_schema() {
    let out = bin().arg("--help-json").output().unwrap();
    assert!(out.status.success(), "--help-json 应成功");
    let text = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(text.trim()).expect("输出必须是合法 JSON");
    assert_eq!(v["kind"], "HELP_SCHEMA");
    assert!(v["version"].as_str().is_some(), "必须带版本号");
    let cmds = v["commands"].as_array().expect("commands 必须是数组");
    assert_eq!(cmds.len(), 14, "schema 必须覆盖 14 个命令");
    for c in cmds {
        assert!(c["name"].as_str().is_some(), "命令必须有 name");
        assert!(c["group"].as_str().is_some(), "命令必须有 group");
        assert!(c["args"].as_array().is_some(), "命令必须有 args 数组");
    }
    assert!(v["global_args"].as_array().is_some(), "必须有 global_args");
}

#[test]
fn bare_invocation_prints_help() {
    let out = bin().output().unwrap();
    assert!(out.status.success(), "裸调用打印帮助应是成功");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("【传输】"), "总帮助应有分组: {text}");
}

#[test]
fn every_command_help_lists_its_name() {
    for name in NAMES {
        let out = bin().arg(name).arg("--help").output().unwrap();
        assert!(
            out.status.success(),
            "{} --help 应成功: {}",
            name,
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(name), "{} --help 应含命令名", name);
    }
}

#[test]
fn unknown_option_is_rejected_with_nonzero_exit() {
    // 用 version 而不是 send：避免未知选项漏过时真的发起一次传输。
    let out = bin().args(["version", "--bogus"]).output().unwrap();
    assert!(!out.status.success(), "未知选项应返回非 0");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("unknown option"),
        "stderr 应指出未知选项: {err}"
    );
}

#[test]
fn streams_range_is_validated() {
    // 旧用例用 `version --streams 0`，会被 unknown option 拦下，根本没测到范围校验（假阳性）。
    // 改用 recv 并补齐必填参数，让校验走到数值范围；validate 在 bind 前就拒，不会挂起。
    let dest = std::env::temp_dir().join("tc-cli-streams-range-check");
    let out = bin()
        .args([
            "recv",
            "--listen",
            "127.0.0.1:0",
            "--dest",
            dest.to_str().unwrap(),
            "--streams",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "--streams 0 应 exit 2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("1-8"), "应说明取值范围: {err}");
}

#[test]
fn non_numeric_streams_is_rejected() {
    // --streams abc 旧版被静默吞掉、按默认 4 流起监听；现在必须在 bind 前 exit 2。
    let dest = std::env::temp_dir().join("tc-cli-streams-abc-check");
    let out = bin()
        .args([
            "recv",
            "--listen",
            "127.0.0.1:0",
            "--dest",
            dest.to_str().unwrap(),
            "--streams",
            "abc",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "--streams abc 应 exit 2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("streams"));
}

#[test]
fn usage_errors_always_exit_two() {
    // AI 靠退出码区分「命令写错了」(2) 和「传输失败」(1)。
    // 这是缺陷修复：旧版未知命令静默 exit 0，AI 无法判断失败。
    let unknown = bin().args(["version", "--bogus"]).output().unwrap();
    assert_eq!(unknown.status.code(), Some(2), "未知选项应 exit 2");

    let missing = bin().args(["send"]).output().unwrap();
    assert_eq!(missing.status.code(), Some(2), "缺必填参数应 exit 2");

    let bad_cmd = bin().arg("nope").output().unwrap();
    assert_eq!(bad_cmd.status.code(), Some(2), "未知命令应 exit 2");
}

#[test]
fn valid_command_still_exits_zero() {
    let out = bin().arg("version").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn json_output_for_core_commands() {
    // version
    let out = bin().args(["--json", "version"]).output().unwrap();
    assert!(out.status.success());
    let v: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(v["kind"], "VERSION");
    assert!(v["version"].as_str().is_some());

    // discover：短超时，输出 DISCOVER 事件
    // 测试进程只绑回环：否则 Windows 防火墙会为 target/debug/tc.exe 弹授权框。
    let out = bin()
        .env("TC_BIND_LOOPBACK", "1")
        .args(["--json", "discover", "--timeout", "1"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["kind"], "DISCOVER");
    assert!(v["count"].is_u64(), "count 应是数字");

    // identity：临时目录
    let dir = std::env::temp_dir().join(format!("tc-cli-identity-{}", tc_test_tag()));
    let out = bin()
        .args(["--json", "identity", "--dir", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(v["kind"], "IDENTITY");
    assert!(v["fingerprint"].as_str().is_some());
}

#[test]
fn default_output_is_unchanged_text() {
    // 不加 --json 时 version 仍输出纯版本号（旧契约）
    let out = bin().arg("version").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.trim().starts_with('{'), "默认输出不应是 JSON");
    assert!(
        text.trim().chars().all(|c| c.is_ascii_digit() || c == '.'),
        "默认应为纯版本号"
    );
    // 与包版本对齐（不写死数字：每次升版都要改测试会把「版本唯一来源」变成两处）
    assert_eq!(text.trim(), env!("CARGO_PKG_VERSION"), "版本应与包版本一致");
}

#[test]
fn global_json_flag_is_accepted_before_command() {
    let out = bin().args(["--json", "version"]).output().unwrap();
    assert!(
        out.status.success(),
        "--json 放命令前应被接受: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn version_flag_prints_only_version_and_exits_zero() {
    // 用户拍板：--version 是通用习惯，打版本号 exit 0，不能掉进"总帮助"分支。
    let out = bin().arg("--version").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "--version 应 exit 0");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        text.trim(),
        env!("CARGO_PKG_VERSION"),
        "--version 只应打版本号: {text}"
    );
    assert!(!text.contains("【传输】"), "--version 不应打总帮助: {text}");
}

#[test]
fn help_json_schema_has_version_and_no_unimplemented_switch() {
    let out = bin().arg("--help-json").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    let globals = v["global_args"].as_array().unwrap();
    let names: Vec<&str> = globals.iter().filter_map(|a| a["name"].as_str()).collect();
    assert!(
        names.contains(&"--version"),
        "schema 必须保留 --version: {names:?}"
    );
    assert!(
        !names.contains(&"--strict-exit"),
        "未实现的 --strict-exit 必须从 schema 删除: {names:?}"
    );
    assert!(
        !text.contains("strict-exit"),
        "schema 全文不应再有 strict-exit 痕迹"
    );
}

#[test]
fn strict_exit_switch_is_gone() {
    let out = bin().args(["--strict-exit", "version"]).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "已删除的开关应作为未知选项被拒: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown option"));
}

#[test]
fn help_command_targets_one_command() {
    let out = bin().args(["help", "trust"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Usage: tc trust"),
        "help trust 应给单命令详情: {text}"
    );
    assert!(text.contains("--alias"), "详情应列出该命令的参数: {text}");
    assert!(!text.contains("【传输】"), "不应回退到总帮助: {text}");

    // 全局开关夹在前面也不能把目标命令定位错
    let with_global = bin().args(["--json", "help", "trust"]).output().unwrap();
    assert_eq!(with_global.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&with_global.stdout).contains("Usage: tc trust"));

    // 没有目标才回落到总帮助
    let bare = bin().arg("help").output().unwrap();
    assert!(String::from_utf8_lossy(&bare.stdout).contains("【传输】"));
}

// ---------------------------------------------------------------------------
// 退出码契约：这些是「178 全绿」以前挡不住的缺口——库层测了 verdict/verified，
// 但 main.rs 把结果翻译成进程退出码那段没人真跑 tc 二进制验证。这里补上。
// 约定：2=用法错；3=对端永久拒绝（untrusted/版本/BUSY）；1=其余运行错误；0=成功。
// ---------------------------------------------------------------------------

/// 用法类错误必须是 exit 2（脚本据此判断「命令写错了，改参数」而不是「重试」）
#[test]
fn usage_errors_exit_2() {
    let cases: &[&[&str]] = &[
        &["bogus-command"],
        &["trust", "bogus-action"],
        &["trust", "approve"],                                 // 缺指纹
        &["send", "--to", "127.0.0.1:65536", "--dir", "/tmp"], // 端口越界
        &["send", "--to", "127.0.0.1:28718", "--dir", ""],     // 空 dir
        &["send", "--to", "127.0.0.1:abc", "--dir", "/tmp"],   // 端口非数字
    ];
    for args in cases {
        let out = bin().args(*args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "`tc {}` 应为用法错 exit 2，实际 {:?}",
            args.join(" "),
            out.status.code()
        );
    }
}

/// 成功路径 exit 0（冒烟）
#[test]
fn version_exits_0() {
    assert_eq!(
        bin().arg("version").output().unwrap().status.code(),
        Some(0)
    );
}

/// 非 UTF-8 参数不得 panic（旧实现 env::args() 会 exit 101 并吐 rustc 路径）
#[cfg(unix)]
#[test]
fn non_utf8_arg_does_not_panic() {
    use std::os::unix::ffi::OsStrExt;
    let bad = std::ffi::OsStr::from_bytes(b"/tmp/\xff\xfe-not-a-path");
    let out = bin()
        .arg("send")
        .arg("--dir")
        .arg(bad)
        .arg("--to")
        .arg("127.0.0.1:1")
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(101),
        "非 UTF-8 参数不能 panic(101)，实际 stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 对端永久拒绝（untrusted）必须 exit 3，让脚本能区分「重试没用」与「网络抖动」
#[test]
fn peer_rejection_exits_3() {
    use std::io::Write;
    // 起一个 closed 信任模式的接收端
    let dir = std::env::temp_dir().join(format!("tc-exit3-{}", tc_test_tag()));
    std::fs::create_dir_all(dir.join("dst")).unwrap();
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"hi").unwrap();
    // 端口不能固定 + PID 取模：并发测试进程或上次崩溃残留会撞端口，
    // send 拿到 connection refused → exit 1 ≠ 3，用例看起来像「信任门禁坏了」。
    // 先 bind :0 各拿一个空闲端口再释放（daemon 立刻抢回去的窗口极小）。
    let (port, manage_port) = {
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let p2 = l2.local_addr().unwrap().port();
        (p1, p2)
    };
    let cfg = dir.join("c.toml");
    let mut f = std::fs::File::create(&cfg).unwrap();
    writeln!(f, "alias=\"t\"").unwrap();
    writeln!(f, "listen=\"127.0.0.1:{port}\"").unwrap();
    writeln!(f, "manage=\"127.0.0.1:{manage_port}\"").unwrap();
    // 路径一律用 TOML 字面量字符串（单引号）：Windows 路径里的反斜杠在双引号里会被当成
    // 转义序列（`C:\Users` 的 `\U` 直接让配置解析失败），daemon 起不来，用例就误判成网络问题。
    writeln!(f, "destination='{}'", dir.join("dst").display()).unwrap();
    writeln!(f, "allow=['{}']", dir.join("dst").display()).unwrap();
    writeln!(f, "identity_dir='{}'", dir.join("id").display()).unwrap();
    writeln!(f, "log_dir='{}'", dir.join("logs").display()).unwrap();
    writeln!(f, "queue_dir='{}'", dir.join("q").display()).unwrap();
    writeln!(f, "trust_mode=\"closed\"").unwrap();
    drop(f);

    let mut daemon = bin()
        .env("TC_BIND_LOOPBACK", "1")
        .arg("daemon")
        .arg("--config")
        .arg(&cfg)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // 轮询端口就绪，最多 10 秒：800ms 在慢机器/杀软扫描时不够，
    // daemon 没起来会被误判成「门禁拒绝」。
    let mut ready = false;
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ready, "接收端 10 秒内没起来（端口 {port}）");

    // 取接收端指纹，明确走 TLS 直连（不给 --peer-fp 会触发 UDP 发现，而发现听不到 127.0.0.1）
    let idout = bin()
        .arg("identity")
        .arg("--dir")
        .arg(dir.join("id"))
        .arg("--json")
        .output()
        .unwrap();
    let idv: serde_json::Value =
        serde_json::from_slice(&idout.stdout).expect("identity --json 应输出 JSON");
    let fp = idv["fingerprint"]
        .as_str()
        .expect("应有 fingerprint")
        .to_string();

    let out = bin()
        .arg("send")
        .arg("--to")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--peer-fp")
        .arg(&fp)
        .arg("--dir")
        .arg(&src)
        .arg("--identity")
        .arg(dir.join("sid"))
        .arg("--history-dir")
        .arg(dir.join("h"))
        .output()
        .unwrap();

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        out.status.code(),
        Some(3),
        "untrusted 应为 exit 3，实际 {:?}，stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}
