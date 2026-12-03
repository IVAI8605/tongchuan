/// 命令定义表：help、参数校验、JSON schema 的唯一事实源。
/// 参数名以 main.rs 代码实际读取的为准，不照抄 usage 行（history 的 `--dir` 是笔误）。
#[derive(Debug, Clone, Copy)]
pub struct ArgSpec {
    pub name: &'static str,
    pub takes_value: bool,
    pub required: bool,
    pub repeatable: bool,
    pub help: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct CmdSpec {
    pub name: &'static str,
    pub group: &'static str,
    pub usage: &'static str,
    pub args: &'static [ArgSpec],
}

/// 只在测试里用来核对「定义表与分发实现没有漏项」；生产代码不需要它，
/// 加 cfg(test) 避免 `cargo build` 的 dead_code 告警。
#[cfg(test)]
pub const EXPECTED_NAMES: &[&str] = &[
    "version", "identity", "send", "dests", "history", "diag", "resend", "recv", "daemon",
    "discover", "queue", "flush", "trust", "update",
];

// 参数构造简写，避免 13 条定义里重复样板。
const fn val(name: &'static str, required: bool, help: &'static str) -> ArgSpec {
    ArgSpec {
        name,
        takes_value: true,
        required,
        repeatable: false,
        help,
    }
}
const fn flag(name: &'static str, help: &'static str) -> ArgSpec {
    ArgSpec {
        name,
        takes_value: false,
        required: false,
        repeatable: false,
        help,
    }
}
const fn many(name: &'static str, required: bool, help: &'static str) -> ArgSpec {
    ArgSpec {
        name,
        takes_value: true,
        required,
        repeatable: true,
        help,
    }
}

static VERSION_ARGS: &[ArgSpec] = &[];
static IDENTITY_ARGS: &[ArgSpec] = &[val("--dir", true, "证书与信任表目录")];
static SEND_ARGS: &[ArgSpec] = &[
    val("--to", true, "对端 IP:PORT"),
    many("--dir", true, "要发送的目录，可重复"),
    val("--config", false, "配置文件路径（解析身份目录）"),
    val("--peer-fp", false, "对端证书指纹（不给则自动发现）"),
    val("--pair-code", false, "配对码"),
    val("--identity", false, "本机身份目录"),
    val("--queue-dir", false, "失败时入队的目录"),
    val("--history-dir", false, "发送历史目录"),
    flag("--retry", "失败按 30s/2m/10m 自动补发"),
    flag("--force", "强制重传并让同名文件让位"),
    val("--dest-id", false, "对端落点标识"),
];
static DESTS_ARGS: &[ArgSpec] = &[
    val("--to", true, "对端 IP:PORT"),
    val("--config", false, "配置文件路径（解析身份目录）"),
    val("--peer-fp", false, "对端证书指纹"),
    val("--pair-code", false, "配对码"),
    val("--identity", false, "本机身份目录"),
];
static HISTORY_ARGS: &[ArgSpec] = &[
    val("--history-dir", false, "发送历史目录"),
    val("--limit", false, "最多显示条数"),
];
static DIAG_ARGS: &[ArgSpec] = &[
    val("--config", false, "配置文件路径"),
    val("--identity", false, "身份目录"),
    val("--out", false, "导出目录"),
    val("--log", false, "日志文件"),
    val("--history-dir", false, "发送历史目录"),
];
static RESEND_ARGS: &[ArgSpec] = &[
    val("--id", false, "历史记录 id，默认 last"),
    val("--config", false, "配置文件路径（解析身份目录）"),
    flag("--failed", "只重发该记录里失败的文件"),
    val("--history-dir", false, "发送历史目录"),
    val("--pair-code", false, "配对码"),
    val("--identity", false, "本机身份目录"),
    flag("--retry", "失败自动补发"),
    flag("--force", "强制重传"),
    val("--dest-id", false, "对端落点标识"),
];
static RECV_ARGS: &[ArgSpec] = &[
    val("--listen", true, "监听地址 IP:PORT"),
    val("--dest", true, "接收落点目录"),
    val("--identity", false, "身份目录（给了才启用 TLS）"),
    val("--pair-code", false, "配对码"),
    val("--trust-mode", false, "closed | open"),
    many("--root-map", false, "根映射 r0=名称，可重复"),
    val("--streams", false, "并行流数 1-8"),
    flag("--announce", "广播本机可接收"),
];
static DAEMON_ARGS: &[ArgSpec] = &[
    val("--config", true, "配置文件路径"),
    flag("--verify", "本次忽略哈希缓存、全部重算"),
];
static DISCOVER_ARGS: &[ArgSpec] = &[
    val("--timeout", false, "发现监听秒数，默认 3"),
    val("--identity", false, "身份目录"),
];
static QUEUE_ARGS: &[ArgSpec] = &[
    val("--dir", true, "队列目录"),
    val("--window", false, "时间窗口分钟数"),
];
static FLUSH_ARGS: &[ArgSpec] = &[
    val("--dir", true, "队列目录"),
    val("--config", false, "配置文件路径（解析身份目录）"),
    val("--window", false, "时间窗口分钟数"),
    val("--history-dir", false, "发送历史目录"),
];
static TRUST_ARGS: &[ArgSpec] = &[
    val("--alias", false, "设备别名（approve/rename 用）"),
    val("--fp", false, "指纹（位置参数之外的写法）"),
    val("--identity", false, "身份目录"),
    val("--config", false, "配置文件路径"),
];

/// 全局选项：所有命令都接受，AI 靠它们切输出模式与行为。
pub static GLOBAL_ARGS: &[ArgSpec] = &[
    flag("--help", "打印帮助"),
    flag("--help-json", "以 JSON 输出命令 schema"),
    flag("--json", "以 JSON 输出事件（默认 key=value）"),
    flag("--version", "打印版本号"),
];

pub static UPDATE_ARGS: &[ArgSpec] = &[
    val("--dest", false, "安装包下载目录（download 必填）"),
    val("--api", false, "更新接口地址（测试/镜像自建时用）"),
];

static COMMANDS: &[CmdSpec] = &[
        CmdSpec {
            name: "version",
            group: "诊断",
            usage: "tc version",
            args: VERSION_ARGS,
        },
        CmdSpec {
            name: "identity",
            group: "设备与信任",
            usage: "tc identity --dir DIR",
            args: IDENTITY_ARGS,
        },
        CmdSpec {
            name: "send",
            group: "传输",
            usage: "tc send --to IP:PORT --dir PATH [--dir PATH...] [--peer-fp HEX] [--pair-code CODE] [--config FILE] [--identity DIR] [--queue-dir DIR] [--history-dir DIR] [--retry] [--force] [--dest-id ID]",
            args: SEND_ARGS,
        },
        CmdSpec {
            name: "dests",
            group: "传输",
            usage: "tc dests --to IP:PORT [--peer-fp HEX] [--pair-code CODE] [--identity DIR] [--config FILE]",
            args: DESTS_ARGS,
        },
        CmdSpec {
            name: "history",
            group: "诊断",
            usage: "tc history [--history-dir DIR] [--limit N]",
            args: HISTORY_ARGS,
        },
        CmdSpec {
            name: "diag",
            group: "诊断",
            usage: "tc diag [--config FILE] [--identity DIR] [--out DIR] [--log FILE] [--history-dir DIR]",
            args: DIAG_ARGS,
        },
        CmdSpec {
            name: "resend",
            group: "传输",
            usage: "tc resend [--id ID|last] [--failed] [--history-dir DIR] [--pair-code CODE] [--identity DIR] [--retry] [--force] [--dest-id ID] [--config FILE]",
            args: RESEND_ARGS,
        },
        CmdSpec {
            name: "recv",
            group: "接收",
            usage: "tc recv --listen IP:PORT --dest PATH [--identity DIR] [--pair-code CODE] [--trust-mode closed|open] [--root-map r0=NAME] [--streams N] [--announce]",
            args: RECV_ARGS,
        },
        CmdSpec {
            name: "daemon",
            group: "接收",
            usage: "tc daemon --config FILE [--verify]",
            args: DAEMON_ARGS,
        },
        CmdSpec {
            name: "discover",
            group: "设备与信任",
            usage: "tc discover [--timeout SEC] [--identity DIR]",
            args: DISCOVER_ARGS,
        },
        CmdSpec {
            name: "queue",
            group: "传输",
            usage: "tc queue --dir DIR [--window MIN]",
            args: QUEUE_ARGS,
        },
        CmdSpec {
            name: "flush",
            group: "传输",
            usage: "tc flush --dir DIR [--window MIN] [--history-dir DIR] [--config FILE]",
            args: FLUSH_ARGS,
        },
        CmdSpec {
            name: "trust",
            group: "设备与信任",
            usage: "tc trust list|pending|approve FP|revoke FP|rename FP --alias NAME [--identity DIR | --config FILE] [--fp HEX]",
            args: TRUST_ARGS,
        },
        CmdSpec {
            name: "update",
            group: "更新",
            usage: "tc update check [--api URL]\ntc update download --dest DIR [--api URL]",
            args: UPDATE_ARGS,
        },
    ];

use crate::cli::error::CliError;
use std::collections::HashSet;

/// 在业务分发前校验参数：识别全局选项、命令名、未知选项、数值范围。
/// 返回命令名（剥离全局选项后）；裸调用返回 "help"。
/// 校验只拒绝非法输入，不改写任何参数——现有 value()/opt()/values() 的读取行为保持原样。
pub fn validate(args: &[String]) -> Result<String, CliError> {
    let globals: HashSet<&str> = GLOBAL_ARGS.iter().map(|a| a.name).collect();
    let mut command: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if globals.contains(a) {
            // 全局开关不取值，直接跳过（--help/--help-json/--json/--version）
            i += 1;
            continue;
        }
        if command.is_none() && !a.starts_with('-') {
            command = Some(a.to_string());
            i += 1;
            continue;
        }
        if !a.starts_with('-') {
            // 位置参数（trust 的 FP、命令的 PATH 等）交给业务层解释
            i += 1;
            continue;
        }
        // 选项：查当前命令的 spec（含全局），未登记即拒绝
        let known = command
            .as_deref()
            .and_then(|c| commands().iter().find(|s| s.name == c))
            .map(|s| s.args)
            .unwrap_or(&[])
            .iter()
            .any(|spec| spec.name == a);
        if !known {
            return Err(CliError::Usage(format!("unknown option {a}")));
        }
        // 取值型选项：跳过紧跟的值
        let takes_value = command
            .as_deref()
            .and_then(|c| commands().iter().find(|s| s.name == c))
            .and_then(|s| s.args.iter().find(|arg| arg.name == a))
            .map(|arg| arg.takes_value)
            .unwrap_or(false);
        if takes_value {
            // 值必须存在且不是另一个 --选项，否则报用法错，不能把选项当值吞掉。
            // 单 '-' 开头（如负数 -1）仍算值，交给下面的数值校验判定。
            match args.get(i + 1) {
                Some(next) if !next.starts_with("--") => i += 2,
                _ => return Err(CliError::Usage(format!("{a} needs a value"))),
            }
        } else {
            i += 1;
        }
    }
    let cmd = command.unwrap_or_else(|| "help".to_string());
    if cmd != "help" && !commands().iter().any(|s| s.name == cmd) {
        return Err(CliError::Usage(format!("unknown command {cmd}")));
    }
    // 帮助请求不检查必填参数：tc <cmd> --help 应总能打印帮助。
    let asking_help = args.iter().any(|a| a == "--help" || a == "--help-json");
    if !asking_help {
        if let Some(spec) = commands().iter().find(|s| s.name == cmd) {
            for arg in spec.args.iter().filter(|a| a.required) {
                if !args.iter().any(|a| a == arg.name) {
                    return Err(CliError::Usage(format!("missing {}", arg.name)));
                }
            }
        }
    }
    // 数值范围：给了值就必须解析成功且在范围内；parse 失败不再静默按默认处理。
    for (key, min, max) in [
        ("--streams", 1u64, 8u64),
        ("--limit", 0, usize::MAX as u64),
        ("--timeout", 0, u64::MAX),
        ("--window", 0, u64::MAX),
    ] {
        if let Some(p) = args.iter().position(|a| a == key) {
            let v = args
                .get(p + 1)
                .ok_or_else(|| CliError::Usage(format!("{key} needs a value")))?;
            let n = v.parse::<u64>().map_err(|_| {
                CliError::Usage(format!("{key} must be an integer in {min}-{max}, got {v}"))
            })?;
            if n < min || n > max {
                return Err(CliError::Usage(format!(
                    "{key} must be {min}-{max}, got {n}"
                )));
            }
        }
    }
    Ok(cmd)
}

pub fn commands() -> &'static [CmdSpec] {
    COMMANDS
}

#[cfg(test)]
mod tests {
    use super::{commands, validate};
    use crate::cli::error::CliError;

    #[test]
    fn config_is_accepted_where_main_reads_it() {
        // 审查发现：这几条命令的代码都读 --config，spec 漏登记会把合法调用拒成 unknown option。
        let cases: &[&[&str]] = &[
            &[
                "send",
                "--config",
                "X",
                "--to",
                "127.0.0.1:1",
                "--dir",
                "/tmp",
            ],
            &["dests", "--config", "X", "--to", "127.0.0.1:1"],
            &["resend", "--config", "X"],
            &["flush", "--config", "X", "--dir", "/tmp"],
        ];
        for c in cases {
            let args: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            assert!(
                validate(&args).is_ok(),
                "{} 应合法: {:?}",
                c.join(" "),
                validate(&args)
            );
        }
    }

    #[test]
    fn invalid_numeric_values_are_usage_errors() {
        // 审查发现：给了值但 parse 失败时旧代码 `if let Ok(n)` 直接跳过，非法值被静默吞掉。
        let cases: &[&[&str]] = &[
            &[
                "recv",
                "--listen",
                "127.0.0.1:1",
                "--dest",
                "/tmp",
                "--streams",
                "9",
            ],
            &[
                "recv",
                "--listen",
                "127.0.0.1:1",
                "--dest",
                "/tmp",
                "--streams",
                "0",
            ],
            &[
                "recv",
                "--listen",
                "127.0.0.1:1",
                "--dest",
                "/tmp",
                "--streams",
                "abc",
            ],
            &["history", "--limit", "abc"],
            &["history", "--limit", "-1"],
            &["discover", "--timeout", "abc"],
            &["queue", "--dir", "/tmp", "--window", "abc"],
            &["queue", "--dir", "/tmp", "--window", "-1"],
        ];
        for c in cases {
            let args: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            match validate(&args) {
                Err(CliError::Usage(_)) => {}
                other => panic!("{} 应为 Usage 错误: {:?}", c.join(" "), other),
            }
        }
    }

    #[test]
    fn valid_numeric_values_are_accepted() {
        let cases: &[&[&str]] = &[
            &[
                "recv",
                "--listen",
                "127.0.0.1:1",
                "--dest",
                "/tmp",
                "--streams",
                "8",
            ],
            &["history", "--limit", "0"],
            &["discover", "--timeout", "1"],
            &["queue", "--dir", "/tmp", "--window", "0"],
        ];
        for c in cases {
            let args: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            assert!(
                validate(&args).is_ok(),
                "{} 应合法: {:?}",
                c.join(" "),
                validate(&args)
            );
        }
    }

    #[test]
    fn value_option_cannot_swallow_next_option() {
        // 旧代码 i += 2 无条件跳下一项：`send --to --json --dir x` 把 --json 当 --to 的值吞了。
        let cases: &[&[&str]] = &[
            &["send", "--to", "--json", "--dir", "/tmp"],
            &["history", "--limit", "--json"],
            &["send", "--to"], // 选项在末尾，没有值
        ];
        for c in cases {
            let args: Vec<String> = c.iter().map(|s| s.to_string()).collect();
            match validate(&args) {
                Err(CliError::Usage(_)) => {}
                other => panic!("{} 应为 Usage 错误: {:?}", c.join(" "), other),
            }
        }
    }

    #[test]
    fn root_map_is_marked_repeatable() {
        // main.rs 的 parse_root_map 用 values() 收全部，帮助文本也写"可重复"，
        // schema 里却用 val() 标成不可重复，AI 会少传根映射。
        let recv = commands().iter().find(|c| c.name == "recv").unwrap();
        let arg = recv.args.iter().find(|a| a.name == "--root-map").unwrap();
        assert!(arg.takes_value, "--root-map 应取值");
        assert!(arg.repeatable, "--root-map 应标为可重复");
    }
}
