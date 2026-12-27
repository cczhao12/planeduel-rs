//! 配置加载：环境变量覆盖、非法值兜底、文件往返（对应 config_env_test.go）。

use super::super::config::ConfigStore;
use super::*;

/// 环境变量覆盖：容器/桌面版靠它把对外端口打开（配置文件默认是关的），且覆盖结果要落盘。
#[test]
fn config_env_overrides() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(&[
        ("PD_PUBLIC_PORT", Some("29090")),
        ("PD_PUBLIC_PORT_ENABLED", Some("1")),
        ("PD_NICK_TTL_DAYS", Some("7")),
    ]);
    let dir = temp_dir();
    let path = dir.join("config.json");
    let store = ConfigStore::load(&path).expect("load");
    let cfg = store.get();
    assert!(
        cfg.public_port_enabled,
        "PD_PUBLIC_PORT_ENABLED=1 应开启对外端口"
    );
    assert_eq!(cfg.public_port, 29090, "端口应为 29090");
    assert_eq!(cfg.nick_ttl_days, 7, "昵称 TTL 应为 7 天");

    let raw = std::fs::read_to_string(&path).expect("read config");
    assert!(raw.contains("29090"), "配置文件应写入覆盖后的端口：{raw}");
    assert!(
        raw.contains("\"public_port_enabled\": true"),
        "配置文件应写入覆盖后的开关：{raw}"
    );
    assert!(raw.contains("\"nick_ttl_days\": 7"));
    // 重新加载（不带环境变量也保留覆盖结果，因为已经落盘）
    drop(_env);
    let again = ConfigStore::load(&path).expect("reload");
    assert!(again.get().public_port_enabled);
    assert_eq!(again.get().public_port, 29090);
}

/// 非法/未设置的环境变量不能破坏配置；默认关闭对外端口（飞牛上的安全默认）。
#[test]
fn config_env_ignores_bad_values() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(&[
        ("PD_PUBLIC_PORT", Some("not-a-port")),
        ("PD_PUBLIC_PORT_ENABLED", None),
        ("PD_NICK_TTL_DAYS", Some("-3")),
    ]);
    let dir = temp_dir();
    let path = dir.join("config.json");
    let store = ConfigStore::load(&path).expect("load");
    let cfg = store.get();
    assert_eq!(cfg.public_port, 28082, "非法端口应回落到默认 28082");
    assert!(!cfg.public_port_enabled, "默认应关闭对外端口");
    assert_eq!(cfg.nick_ttl_days, 30, "非法 TTL 应回落 30");
    assert!(!path.exists(), "没有变化时不应写文件");
}

/// 环境变量的各种真值写法、边界值。
#[test]
fn config_env_value_parsing() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (raw, want) in [
        ("1", true),
        ("true", true),
        ("TRUE", true),
        ("Yes", true),
        ("on", true),
        ("0", false),
        ("off", false),
    ] {
        let _env = EnvGuard::set(&[("PD_PUBLIC_PORT_ENABLED", Some(raw))]);
        let dir = temp_dir();
        let store = ConfigStore::load(dir.join("config.json")).expect("load");
        assert_eq!(
            store.get().public_port_enabled,
            want,
            "PD_PUBLIC_PORT_ENABLED={raw}"
        );
    }
    let _env = EnvGuard::set(&[
        ("PD_PUBLIC_PORT", Some("65536")),
        ("PD_NICK_TTL_DAYS", Some("0")),
    ]);
    let dir = temp_dir();
    let store = ConfigStore::load(dir.join("config.json")).expect("load");
    assert_eq!(store.get().public_port, 28082, "越界端口应忽略");
    assert_eq!(store.get().nick_ttl_days, 30, "0 天 TTL 应忽略");
}

/// 配置文件往返：合法文件保留值、update 原子落盘、坏 JSON 报错、0 值被纠正。
#[test]
fn config_file_roundtrip_and_invalid() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(&[
        ("PD_PUBLIC_PORT", None),
        ("PD_PUBLIC_PORT_ENABLED", None),
        ("PD_NICK_TTL_DAYS", None),
    ]);
    let dir = temp_dir();
    let path = dir.join("config.json");

    std::fs::write(
        &path,
        r#"{"public_port_enabled":true,"public_port":29001,"nick_ttl_days":5}"#,
    )
    .unwrap();
    let store = ConfigStore::load(&path).expect("load");
    assert_eq!(store.get().public_port, 29001);
    let updated = store.update(|c| c.public_port = 29002).expect("update");
    assert_eq!(updated.public_port, 29002);
    let again = ConfigStore::load(&path).expect("reload");
    assert_eq!(again.get().public_port, 29002);
    assert!(again.get().public_port_enabled);
    assert_eq!(again.get().nick_ttl_days, 5);

    // 非法 JSON → 报错（带中文提示 + 路径）
    std::fs::write(&path, "{oops").unwrap();
    let err = match ConfigStore::load(&path) {
        Ok(_) => panic!("bad json 应报错"),
        Err(e) => e,
    };
    assert!(err.contains("解析失败"), "错误文案不对：{err}");

    // 端口 0 / TTL 0 被纠正，且写回磁盘
    std::fs::write(&path, r#"{"public_port":0,"nick_ttl_days":0}"#).unwrap();
    let fixed = ConfigStore::load(&path).expect("load");
    assert_eq!(fixed.get().public_port, 28082);
    assert_eq!(fixed.get().nick_ttl_days, 30);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        raw.contains("28082") && raw.contains("\"nick_ttl_days\": 30"),
        "{raw}"
    );

    // 空文件 → 默认值
    std::fs::write(&path, "").unwrap();
    let empty = ConfigStore::load(&path).expect("load empty");
    assert_eq!(empty.get(), super::super::config::Config::default());
}
