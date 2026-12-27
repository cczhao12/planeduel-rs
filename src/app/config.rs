//! 应用级配置：数据目录下的 `config.json`，支持环境变量覆盖与原子落盘。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rand::RngCore;
use serde::{Deserialize, Serialize};

/// 应用级设置，落盘在数据目录的 config.json。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// 独立端口对外访问开关
    pub public_port_enabled: bool,
    pub public_port: i32,
    /// 游客昵称保留天数
    pub nick_ttl_days: i32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            public_port_enabled: false,
            public_port: 28082,
            nick_ttl_days: 30,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct ConfigStore {
    mu: Mutex<Config>,
    path: PathBuf,
}

impl ConfigStore {
    /// 读取配置；文件不存在或为空时用默认值。非法值（端口 0、TTL<=0）会被纠正。
    pub fn load(path: impl AsRef<Path>) -> Result<ConfigStore, String> {
        let path = path.as_ref().to_path_buf();
        let mut cfg = Config::default();
        let mut changed = false;

        let raw = fs::read(&path).ok().filter(|b| !b.is_empty());
        if let Some(b) = &raw {
            cfg = serde_json::from_slice(b)
                .map_err(|e| format!("配置文件 {} 解析失败: {}", path.display(), e))?;
            // 0.9.6 起不再有管理口令：旧配置里残留的字段顺手清掉
            if String::from_utf8_lossy(b).contains("admin_token") {
                changed = true;
            }
        }
        if cfg.public_port == 0 {
            cfg.public_port = 28082;
            changed = true;
        }
        if cfg.nick_ttl_days <= 0 {
            cfg.nick_ttl_days = 30;
            changed = true;
        }

        // 环境变量覆盖（容器/桌面版部署用；优先级高于 config.json，每次启动生效）
        //   PD_PUBLIC_PORT           对外端口号
        //   PD_PUBLIC_PORT_ENABLED   是否开启对外端口（1/true/yes/on）
        //   PD_NICK_TTL_DAYS         游客昵称兜底 TTL（天）
        if let Some(v) = env_trimmed("PD_PUBLIC_PORT") {
            if let Ok(p) = v.parse::<i32>() {
                if (1..=65535).contains(&p) && cfg.public_port != p {
                    cfg.public_port = p;
                    changed = true;
                }
            }
        }
        if let Some(v) = env_trimmed("PD_PUBLIC_PORT_ENABLED") {
            let on = v == "1"
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
                || v.eq_ignore_ascii_case("on");
            if cfg.public_port_enabled != on {
                cfg.public_port_enabled = on;
                changed = true;
            }
        }
        if let Some(v) = env_trimmed("PD_NICK_TTL_DAYS") {
            if let Ok(n) = v.parse::<i32>() {
                if n > 0 && cfg.nick_ttl_days != n {
                    cfg.nick_ttl_days = n;
                    changed = true;
                }
            }
        }

        let store = ConfigStore {
            mu: Mutex::new(cfg),
            path,
        };
        if changed {
            store.save()?;
        }
        Ok(store)
    }

    pub fn get(&self) -> Config {
        lock(&self.mu).clone()
    }

    /// 在锁内修改配置并原子落盘（先写临时文件再 rename）。
    pub fn update<F: FnOnce(&mut Config)>(&self, f: F) -> Result<Config, String> {
        let mut guard = lock(&self.mu);
        let mut next = guard.clone();
        f(&mut next);
        *guard = next;
        self.save_locked(&guard)?;
        Ok(guard.clone())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn save(&self) -> Result<(), String> {
        let guard = lock(&self.mu);
        self.save_locked(&guard)
    }

    fn save_locked(&self, cfg: &Config) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
        }
        let b = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
        let tmp = PathBuf::from(format!("{}.tmp", self.path.display()));
        fs::write(&tmp, &b).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }
}

fn env_trimmed(key: &str) -> Option<String> {
    let v = std::env::var(key).ok()?;
    let t = v.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// 生成 n 字节随机数的 base64url（无填充）形式。
pub fn random_token(n: usize) -> String {
    use base64::Engine;
    let mut b = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}
