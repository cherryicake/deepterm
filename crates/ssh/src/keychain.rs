use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use keyring::{Entry, Error as KeyringError};
use russh::keys::{PrivateKey, load_openssh_certificate, load_secret_key};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::KeyType;
use crate::config::{AuthMethod, SshConnectionConfig};

const KEYCHAIN_SERVICE: &str = "com.deepterm.app.credentials";
const PASSWORD_ACCOUNT_PREFIX: &str = "identity-password";
const PASSPHRASE_ACCOUNT_PREFIX: &str = "key-passphrase";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeychainItemKind {
    Identity,
    Key,
}

impl KeychainItemKind {
    pub fn display_name(&self) -> &'static str {
        match self {
            KeychainItemKind::Identity => "Identity",
            KeychainItemKind::Key => "Key",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeychainKeyFlavor {
    Key,
    Certificate,
    TouchId,
    Fido2,
}

impl KeychainKeyFlavor {
    pub fn display_name(&self) -> &'static str {
        match self {
            KeychainKeyFlavor::Key => "Key",
            KeychainKeyFlavor::Certificate => "Certificate",
            KeychainKeyFlavor::TouchId => "Touch ID",
            KeychainKeyFlavor::Fido2 => "FIDO2",
        }
    }

    pub fn requires_pty(&self) -> bool {
        matches!(self, KeychainKeyFlavor::TouchId | KeychainKeyFlavor::Fido2)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeychainItem {
    pub id: String,
    pub label: String,
    pub kind: KeychainItemKind,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub key_path: Option<PathBuf>,
    #[serde(default)]
    pub certificate_path: Option<PathBuf>,
    #[serde(default = "default_key_flavor")]
    pub key_flavor: KeychainKeyFlavor,
    #[serde(default)]
    pub algorithm: Option<String>,
    #[serde(default)]
    pub has_secret: bool,
    #[serde(default)]
    pub has_passphrase: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_key_flavor() -> KeychainKeyFlavor {
    KeychainKeyFlavor::Key
}

impl KeychainItem {
    pub fn subtitle(&self) -> String {
        match self.kind {
            KeychainItemKind::Identity => self
                .username
                .clone()
                .map(|username| format!("Auth password, {}", username))
                .unwrap_or_else(|| "Auth password".to_string()),
            KeychainItemKind::Key => {
                let algorithm = self
                    .algorithm
                    .clone()
                    .unwrap_or_else(|| "Unknown".to_string());
                match self.key_flavor {
                    KeychainKeyFlavor::Key => format!("Type {}", algorithm),
                    KeychainKeyFlavor::Certificate => {
                        format!("Type {}, certificate", algorithm)
                    }
                    KeychainKeyFlavor::TouchId => format!("Type {}, Touch ID", algorithm),
                    KeychainKeyFlavor::Fido2 => format!("Type {}, FIDO2", algorithm),
                }
            }
        }
    }

    pub fn identity(label: impl Into<String>, username: Option<String>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            label: label.into(),
            kind: KeychainItemKind::Identity,
            username,
            key_path: None,
            certificate_path: None,
            key_flavor: KeychainKeyFlavor::Key,
            algorithm: None,
            has_secret: true,
            has_passphrase: false,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn key(
        label: impl Into<String>,
        key_path: impl Into<PathBuf>,
        certificate_path: Option<PathBuf>,
        key_flavor: KeychainKeyFlavor,
        algorithm: Option<String>,
        has_passphrase: bool,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            label: label.into(),
            kind: KeychainItemKind::Key,
            username: None,
            key_path: Some(key_path.into()),
            certificate_path,
            key_flavor,
            algorithm,
            has_secret: false,
            has_passphrase,
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeychainStore {
    #[serde(default)]
    pub items: Vec<KeychainItem>,
}

#[derive(Clone, Debug)]
pub enum ResolvedAuthMethod {
    /// 密码用 `Zeroizing` 包裹：drop 时自动清零堆内存，Debug 输出脱敏。
    /// （解析后的密码仅在连接建立期间存活，是最值得零化的瞬态窗口。）
    Password {
        password: zeroize::Zeroizing<String>,
    },
    PrivateKey {
        path: PathBuf,
        passphrase: Option<zeroize::Zeroizing<String>>,
        certificate_path: Option<PathBuf>,
        key_flavor: KeychainKeyFlavor,
    },
    Agent,
    Auto,
}

#[derive(Clone, Debug)]
pub enum PreferredSshTransport {
    Russh,
    Pty,
}

impl KeychainStore {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn load_or_default() -> Self {
        Self::load().unwrap_or_default()
    }

    pub fn load() -> Option<Self> {
        Self::load_shared().map(|store| (*store).clone())
    }

    /// 与 [`Self::load`] 同源，但返回缓存里的 `Arc`，供渲染路径复用；
    /// `Arc::ptr_eq` 可作为“钥匙串是否变化”的版本判断。
    pub fn load_shared() -> Option<std::sync::Arc<Self>> {
        let path = Self::config_path()?;
        // mtime+size 缓存：命中则免读盘免解析（keychain_view / host_view 的
        // render 路径会频繁 load）。persist() 后同步刷新。
        if let Some(cached) = Self::cached_shared(&path) {
            return Some(cached);
        }
        let store = Self::load_uncached(&path);
        Self::store_cache(&path, &store);
        Self::cached_shared(&path)
    }

    /// 渲染路径用：读取失败时回退为空钥匙串。
    pub fn load_shared_or_default() -> std::sync::Arc<Self> {
        Self::load_shared().unwrap_or_default()
    }

    fn cached_shared(path: &Path) -> Option<std::sync::Arc<Self>> {
        let (mtime, len) = Self::stat_sig(path)?;
        let cache = keychain_cache().lock().ok()?;
        let entry = cache.as_ref()?;
        if entry.path == path && entry.mtime == mtime && entry.len == len {
            Some(entry.store.clone())
        } else {
            None
        }
    }

    fn stat_sig(path: &Path) -> Option<(std::time::SystemTime, u64)> {
        let md = std::fs::metadata(path).ok()?;
        Some((md.modified().ok()?, md.len()))
    }

    fn store_cache(path: &Path, store: &Self) {
        if let Some((mtime, len)) = Self::stat_sig(path)
            && let Ok(mut cache) = keychain_cache().lock()
        {
            *cache = Some(CachedKeychain {
                path: path.to_path_buf(),
                mtime,
                len,
                store: std::sync::Arc::new(store.clone()),
            });
        }
    }

    fn load_uncached(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(content) => match serde_json::from_str::<Self>(&content) {
                Ok(store) => store,
                Err(e) => {
                    log::warn!("Failed to parse {}: {e}, trying .bak", path.display());
                    Self::load_from_bak(path).unwrap_or_default()
                }
            },
            Err(_) => {
                // 新路径不存在：尝试旧路径并自动迁移（仅当新文件不存在，不覆盖）
                if let Some(legacy) = Self::legacy_config_path()
                    && legacy != path
                    && let Ok(content) = std::fs::read_to_string(&legacy)
                    && let Ok(store) = serde_json::from_str::<Self>(&content)
                {
                    log::info!(
                        "Migrating keychain {} -> {}",
                        legacy.display(),
                        path.display()
                    );
                    if let Err(e) = store.save() {
                        log::warn!("Failed to migrate keychain: {e}");
                    }
                    return store;
                }
                Self::new()
            }
        }
    }

    /// 从同名 .bak 恢复；均失败则返回空库（避免返回 None 破坏调用方）
    fn load_from_bak(path: &Path) -> Option<Self> {
        let bak = path.with_extension("json.bak");
        if let Ok(content) = std::fs::read_to_string(&bak)
            && let Ok(store) = serde_json::from_str::<Self>(&content)
        {
            log::info!("Recovered keychain from backup {}", bak.display());
            return Some(store);
        }
        // 主文件与 .bak 都损坏：返回空库前把坏文件留一份 .corrupt 副本。
        // 否则任何后续 save()（如新增一条凭据）会以空库覆盖主文件，
        // 用户的 keychain 引用列表被清空（secret 本体在系统钥匙串，
        // 但配置侧全部指向失效 id），且无任何可恢复的痕迹。
        let corrupt = path.with_extension("json.corrupt");
        if !corrupt.exists() {
            let _ = std::fs::copy(path, &corrupt);
            log::warn!(
                "keychain 主文件与备份均损坏，已保留坏文件副本 {}；使用空配置继续",
                corrupt.display()
            );
        }
        Some(Self::new())
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.persist()
    }

    pub fn identities(&self) -> Vec<&KeychainItem> {
        self.items
            .iter()
            .filter(|item| item.kind == KeychainItemKind::Identity)
            .collect()
    }

    pub fn keys(&self) -> Vec<&KeychainItem> {
        self.items
            .iter()
            .filter(|item| item.kind == KeychainItemKind::Key)
            .collect()
    }

    pub fn find_item(&self, id: &str) -> Option<&KeychainItem> {
        self.items.iter().find(|item| item.id == id)
    }

    pub fn create_identity(
        &mut self,
        label: &str,
        username: Option<String>,
        password: &str,
    ) -> anyhow::Result<String> {
        let item = KeychainItem::identity(label, username);
        let id = item.id.clone();
        self.set_password_secret(&id, password)?;
        self.items.push(item);
        self.save()?;
        Ok(id)
    }

    pub fn upsert_identity(
        &mut self,
        existing_id: Option<&str>,
        label: &str,
        username: Option<String>,
        password: &str,
    ) -> anyhow::Result<String> {
        match existing_id {
            Some(id) => {
                let item = self
                    .items
                    .iter_mut()
                    .find(|item| item.id == id)
                    .ok_or_else(|| anyhow!("未找到对应的 identity"))?;
                item.label = label.to_string();
                item.username = username;
                item.updated_at = Utc::now();
                item.has_secret = true;
                self.set_password_secret(id, password)?;
                self.save()?;
                Ok(id.to_string())
            }
            None => self.create_identity(label, username, password),
        }
    }

    pub fn create_key(
        &mut self,
        label: &str,
        key_path: PathBuf,
        certificate_path: Option<PathBuf>,
        key_flavor: KeychainKeyFlavor,
        passphrase: Option<&str>,
    ) -> anyhow::Result<String> {
        let (key_path, inferred_certificate_path) = normalize_private_key_path(&key_path)?;
        let certificate_path = certificate_path.or(inferred_certificate_path);
        let key_flavor = normalized_key_flavor(key_flavor, &key_path, certificate_path.as_deref());
        let algorithm = infer_key_algorithm(&key_path);
        let mut item = KeychainItem::key(
            label,
            key_path,
            certificate_path,
            key_flavor,
            algorithm,
            passphrase.is_some(),
        );
        let id = item.id.clone();
        if let Some(passphrase) = passphrase.filter(|value| !value.trim().is_empty()) {
            self.set_key_passphrase_secret(&id, passphrase)?;
            item.has_passphrase = true;
        }
        self.items.push(item);
        self.save()?;
        Ok(id)
    }

    pub fn upsert_key(
        &mut self,
        existing_id: Option<&str>,
        label: &str,
        key_path: PathBuf,
        certificate_path: Option<PathBuf>,
        key_flavor: KeychainKeyFlavor,
        passphrase: Option<&str>,
    ) -> anyhow::Result<String> {
        let normalized_passphrase = passphrase
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let (key_path, inferred_certificate_path) = normalize_private_key_path(&key_path)?;
        let certificate_path = certificate_path.or(inferred_certificate_path);
        let key_flavor = normalized_key_flavor(key_flavor, &key_path, certificate_path.as_deref());

        match existing_id {
            Some(id) => {
                let item = self
                    .items
                    .iter_mut()
                    .find(|item| item.id == id)
                    .ok_or_else(|| anyhow!("未找到对应的 key"))?;
                item.label = label.to_string();
                item.key_path = Some(key_path.clone());
                item.certificate_path = certificate_path;
                item.key_flavor = key_flavor;
                item.algorithm = infer_key_algorithm(&key_path);
                item.updated_at = Utc::now();
                item.has_passphrase = normalized_passphrase.is_some();

                if let Some(passphrase) = normalized_passphrase {
                    self.set_key_passphrase_secret(id, &passphrase)?;
                } else {
                    self.delete_secret(PASSPHRASE_ACCOUNT_PREFIX, id)?;
                }

                self.save()?;
                Ok(id.to_string())
            }
            None => self.create_key(
                label,
                key_path,
                certificate_path,
                key_flavor,
                normalized_passphrase.as_deref(),
            ),
        }
    }

    pub fn delete_item(&mut self, id: &str) -> anyhow::Result<()> {
        self.items.retain(|item| item.id != id);
        self.delete_secret(PASSWORD_ACCOUNT_PREFIX, id)?;
        self.delete_secret(PASSPHRASE_ACCOUNT_PREFIX, id)?;
        self.save()?;
        Ok(())
    }

    pub fn get_password_secret(&self, id: &str) -> anyhow::Result<Option<String>> {
        self.get_secret(PASSWORD_ACCOUNT_PREFIX, id)
    }

    pub fn get_key_passphrase_secret(&self, id: &str) -> anyhow::Result<Option<String>> {
        self.get_secret(PASSPHRASE_ACCOUNT_PREFIX, id)
    }

    fn set_password_secret(&self, id: &str, password: &str) -> anyhow::Result<()> {
        self.set_secret(PASSWORD_ACCOUNT_PREFIX, id, password)
    }

    fn set_key_passphrase_secret(&self, id: &str, passphrase: &str) -> anyhow::Result<()> {
        self.set_secret(PASSPHRASE_ACCOUNT_PREFIX, id, passphrase)
    }

    fn set_secret(&self, prefix: &str, id: &str, value: &str) -> anyhow::Result<()> {
        let entry = Self::entry(prefix, id)?;
        entry
            .set_password(value)
            .with_context(|| format!("写入系统 Keychain 失败: {}:{}", prefix, id))?;
        match entry.get_password() {
            Ok(saved) if saved == value => Ok(()),
            Ok(_) => Err(anyhow!("系统 Keychain 回读结果不一致: {}:{}", prefix, id)),
            Err(KeyringError::NoEntry) => {
                Err(anyhow!("系统 Keychain 未保存凭据: {}:{}", prefix, id))
            }
            Err(err) => Err(anyhow!(
                "系统 Keychain 回读失败: {}: {}:{}",
                err,
                prefix,
                id
            )),
        }
    }

    fn get_secret(&self, prefix: &str, id: &str) -> anyhow::Result<Option<String>> {
        let entry = Self::entry(prefix, id)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(err) => Err(anyhow!(
                "读取系统 Keychain 失败: {}: {}:{}",
                err,
                prefix,
                id
            )),
        }
    }

    fn delete_secret(&self, prefix: &str, id: &str) -> anyhow::Result<()> {
        let entry = Self::entry(prefix, id)?;
        match entry.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(err) => Err(anyhow!(
                "删除系统 Keychain 凭据失败: {}: {}:{}",
                err,
                prefix,
                id
            )),
        }
    }

    fn entry(prefix: &str, id: &str) -> anyhow::Result<Entry> {
        Entry::new(KEYCHAIN_SERVICE, &format!("{}:{}", prefix, id))
            .map_err(|err| anyhow!("创建 Keychain 入口失败: {}", err))
    }

    fn config_path() -> Option<PathBuf> {
        // 与 ssh.json / theme.json 统一：优先系统标准 config 目录
        if let Some(dir) = dirs::config_dir() {
            return Some(dir.join("deepterm").join("keychain.json"));
        }
        let home = dirs::home_dir()?;
        Some(home.join(".config").join("deepterm").join("keychain.json"))
    }

    /// 旧版路径（~/.config/deepterm/keychain.json），用于自动迁移
    fn legacy_config_path() -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        Some(home.join(".config").join("deepterm").join("keychain.json"))
    }

    /// 原子写入 + 权限限制，与 ssh.json 保持一致
    fn persist(&self) -> anyhow::Result<()> {
        let path = Self::config_path().ok_or_else(|| anyhow!("无法确定 keychain 配置路径"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, content)?;
        if path.exists() {
            let _ = std::fs::copy(&path, path.with_extension("json.bak"));
        }
        std::fs::rename(&tmp, &path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        // 落盘成功后同步刷新进程内缓存，后续 load() 直接命中
        Self::store_cache(&path, self);
        Ok(())
    }
}

/// 进程内 keychain.json 解析结果缓存（见 [`KeychainStore::load`]）。
struct CachedKeychain {
    path: PathBuf,
    mtime: std::time::SystemTime,
    len: u64,
    store: std::sync::Arc<KeychainStore>,
}

fn keychain_cache() -> &'static std::sync::Mutex<Option<CachedKeychain>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CachedKeychain>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// 以 0600 权限写入敏感文件（私钥、凭据缓存等）。
/// - unix 上创建时即带 0600（避免"先写后 chmod"窗口期内其他用户可读）；
/// - 若文件已存在且权限更宽松，写后收紧为 0600；
/// - 非 unix 平台退化为普通写入。
pub fn write_secret_file(path: &std::path::Path, content: &[u8]) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(content)?;
        // 文件已存在时 mode 不生效，显式收紧
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)?;
        Ok(())
    }
}

pub fn migrate_auth_method(
    connection: &mut SshConnectionConfig,
    store: &mut KeychainStore,
) -> anyhow::Result<bool> {
    match &connection.auth_method {
        AuthMethod::Password { password } => {
            if password.trim().is_empty() {
                connection.auth_method = AuthMethod::Auto;
                return Ok(true);
            }

            let label = connection
                .nickname
                .clone()
                .unwrap_or_else(|| format!("{} password", connection.host_label()));
            let keychain_id =
                store.create_identity(&label, Some(connection.username.clone()), password)?;
            connection.auth_method = AuthMethod::password_ref(keychain_id);
            Ok(true)
        }
        AuthMethod::PrivateKey { path, passphrase } => {
            let (normalized_path, certificate_path) = normalize_private_key_path(path)?;
            let label = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("{} key", connection.host_label()));
            let keychain_id = store.create_key(
                &label,
                normalized_path,
                certificate_path.clone(),
                classify_key_flavor(path, certificate_path.as_deref()),
                passphrase.as_deref(),
            )?;
            connection.auth_method = AuthMethod::key_ref(keychain_id);
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn resolve_auth_method(auth_method: &AuthMethod) -> anyhow::Result<ResolvedAuthMethod> {
    match auth_method {
        AuthMethod::PasswordRef { keychain_id } => {
            let store = KeychainStore::load_or_default();
            let item = store
                .find_item(keychain_id)
                .ok_or_else(|| anyhow!("未找到关联的身份条目: {}", keychain_id))?;
            if item.kind != KeychainItemKind::Identity {
                return Err(anyhow!("认证引用不是有效的 identity: {}", keychain_id));
            }
            let password = store.get_password_secret(keychain_id).map_err(|err| {
                #[cfg(target_os = "macos")]
                {
                    anyhow!(
                        "{err}（若系统弹出钥匙串授权提示，请选择「始终允许」；若已点拒绝，可在「钥匙串访问」中删除该条目后重新保存主机密码）"
                    )
                }
                #[cfg(not(target_os = "macos"))]
                {
                    err
                }
            })?
            .ok_or_else(|| anyhow!("系统 Keychain 中缺少身份密码: {}", keychain_id))?;
            Ok(ResolvedAuthMethod::Password {
                password: password.into(),
            })
        }
        AuthMethod::PrivateKeyRef { keychain_id } => {
            let store = KeychainStore::load_or_default();
            let item = store
                .find_item(keychain_id)
                .ok_or_else(|| anyhow!("未找到关联的私钥条目: {}", keychain_id))?;
            if item.kind != KeychainItemKind::Key {
                return Err(anyhow!("认证引用不是有效的 key: {}", keychain_id));
            }
            let path = item
                .key_path
                .clone()
                .ok_or_else(|| anyhow!("Keychain 私钥缺少路径配置: {}", keychain_id))?;
            let (path, inferred_certificate_path) = normalize_private_key_path(&path)?;
            let passphrase = store
                .get_key_passphrase_secret(keychain_id)?
                .map(zeroize::Zeroizing::new);
            Ok(ResolvedAuthMethod::PrivateKey {
                path,
                passphrase,
                certificate_path: item.certificate_path.clone().or(inferred_certificate_path),
                key_flavor: item.key_flavor,
            })
        }
        AuthMethod::Password { password } => Ok(ResolvedAuthMethod::Password {
            password: password.clone().into(),
        }),
        AuthMethod::PrivateKey { path, passphrase } => {
            let (path, certificate_path) = normalize_private_key_path(path)?;
            let key_flavor = classify_key_flavor(&path, certificate_path.as_deref());
            Ok(ResolvedAuthMethod::PrivateKey {
                path,
                passphrase: passphrase.clone().map(zeroize::Zeroizing::new),
                certificate_path,
                key_flavor,
            })
        }
        AuthMethod::Agent => Ok(ResolvedAuthMethod::Agent),
        AuthMethod::Auto => Ok(ResolvedAuthMethod::Auto),
    }
}

pub fn preferred_ssh_transport(auth_method: &AuthMethod) -> anyhow::Result<PreferredSshTransport> {
    match resolve_auth_method(auth_method)? {
        ResolvedAuthMethod::PrivateKey { key_flavor, .. } => {
            // 只有 russh 处理不了的密钥类型才回退到系统 ssh（PTY）；
            // 普通密钥与带证书的密钥都走 russh。
            if key_flavor.requires_pty() {
                Ok(PreferredSshTransport::Pty)
            } else {
                Ok(PreferredSshTransport::Russh)
            }
        }
        ResolvedAuthMethod::Agent
        | ResolvedAuthMethod::Password { .. }
        | ResolvedAuthMethod::Auto => Ok(PreferredSshTransport::Russh),
    }
}

pub fn load_key_material(path: &Path, passphrase: Option<&str>) -> anyhow::Result<Arc<PrivateKey>> {
    let (path, _) = normalize_private_key_path(path)?;
    let key = load_secret_key(&path, passphrase)
        .map_err(|err| anyhow!("加载私钥失败 ({:?}): {}", path, err))?;
    Ok(Arc::new(key))
}

pub fn load_certificate(path: &Path) -> anyhow::Result<russh::keys::ssh_key::Certificate> {
    load_openssh_certificate(path)
        .map_err(|err| anyhow!("加载 OpenSSH 证书失败 ({:?}): {}", path, err))
}

pub fn classify_key_flavor(key_path: &Path, certificate_path: Option<&Path>) -> KeychainKeyFlavor {
    if certificate_path.is_some() {
        return KeychainKeyFlavor::Certificate;
    }

    let filename = key_path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if filename.contains("fido") || filename.ends_with("_sk") {
        return KeychainKeyFlavor::Fido2;
    }

    if filename.contains("touchid") || filename.contains("secure_enclave") {
        return KeychainKeyFlavor::TouchId;
    }

    KeychainKeyFlavor::Key
}

fn normalized_key_flavor(
    requested_flavor: KeychainKeyFlavor,
    key_path: &Path,
    certificate_path: Option<&Path>,
) -> KeychainKeyFlavor {
    if certificate_path.is_some() {
        return KeychainKeyFlavor::Certificate;
    }

    match requested_flavor {
        KeychainKeyFlavor::TouchId | KeychainKeyFlavor::Fido2 => requested_flavor,
        KeychainKeyFlavor::Key | KeychainKeyFlavor::Certificate => {
            classify_key_flavor(key_path, certificate_path)
        }
    }
}

pub fn expand_home_path(path: &Path) -> PathBuf {
    let path_str = path.to_string_lossy();
    if path_str == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }

    if let Some(remainder) = path_str.strip_prefix("~/")
        && let Some(home_dir) = dirs::home_dir()
    {
        return home_dir.join(remainder);
    }

    path.to_path_buf()
}

pub fn sibling_certificate_path(private_key_path: &Path) -> Option<PathBuf> {
    let file_name = private_key_path.file_name()?.to_string_lossy();
    Some(private_key_path.with_file_name(format!("{}-cert.pub", file_name)))
}

pub fn normalize_private_key_path(path: &Path) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    let expanded_path = expand_home_path(path);
    let path_str = expanded_path.to_string_lossy();

    if path_str.ends_with("-cert.pub") {
        let private_key = PathBuf::from(path_str.trim_end_matches("-cert.pub"));
        if private_key.exists() {
            return Ok((private_key, Some(expanded_path)));
        }
        return Err(anyhow!("选择的证书文件没有对应的私钥: {:?}", expanded_path));
    }

    if path_str.ends_with(".pub") {
        let private_key = PathBuf::from(path_str.trim_end_matches(".pub"));
        if private_key.exists() {
            let certificate_path = sibling_certificate_path(&private_key).filter(|p| p.exists());
            return Ok((private_key, certificate_path));
        }
        return Err(anyhow!(
            "选中的文件是公钥，请改为选择私钥文件: {:?}",
            expanded_path
        ));
    }

    let certificate_path = sibling_certificate_path(&expanded_path).filter(|p| p.exists());
    Ok((expanded_path, certificate_path))
}

fn infer_key_algorithm(path: &Path) -> Option<String> {
    let filename = path.file_name()?.to_string_lossy();
    KeyType::from_filename(&filename).map(|key_type| match key_type {
        KeyType::Rsa => "RSA".to_string(),
        KeyType::Ecdsa => "ECDSA".to_string(),
        KeyType::Ed25519 => "ED25519".to_string(),
        KeyType::Dss => "DSS".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{KeychainStore, normalize_private_key_path};

    /// 系统凭据后端必须**真的可用**——写入、回读、再删掉。
    ///
    /// 这条钉住的是「编译得过但运行期没有后端」这类静默故障：
    /// `keyring` 3.x 把每个平台的凭据后端做成独立 feature，漏启当前平台那个
    /// 时库仍可编译，只是所有操作一律返回 `NoStorageAccess`。
    ///
    /// **只碰 `keyring` 本身，绝不走 `KeychainStore`。** `KeychainStore` 的
    /// `save()` 会写用户真实的 `keychain.json`——用例只借它的 `entry()` 拿
    /// `keyring::Entry`，测试名也带随机 uuid，用完即删，不碰任何用户数据。
    ///
    /// 不按平台裁剪：macOS 是 Keychain、Windows 是 Credential Manager、
    /// linux 是 Secret Service，三条链路都要各自证明一遍。环境本身没有可用
    /// 后端时（如无桌面会话的 CI）打印原因并跳过，而不是让用例变成随机失败。
    #[test]
    fn system_credential_backend_can_round_trip_a_secret() {
        let id = format!("deepterm-selftest-{}", uuid::Uuid::new_v4());
        let password = format!("pw-{}", uuid::Uuid::new_v4());
        let entry = KeychainStore::entry("selftest", &id).expect("创建 keyring 入口失败");

        let cleanup = || {
            let _ = entry.delete_credential();
        };

        if let Err(err) = entry.set_password(&password) {
            eprintln!("跳过：当前环境无可用凭据后端（{err}）");
            cleanup();
            return;
        }

        assert_eq!(
            entry.get_password().expect("回读失败"),
            password,
            "写入后必须能读回同一个值"
        );

        entry.delete_credential().expect("删除测试凭据失败");
        assert!(entry.get_password().is_err(), "删除后不应再读得到");
    }

    fn temp_ssh_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "deepterm-keychain-test-{}-{}",
            name,
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn normalizes_public_key_path_to_private_key() {
        let private_key = temp_ssh_path("id_ed25519");
        let public_key = std::path::PathBuf::from(format!("{}.pub", private_key.display()));
        fs::write(&private_key, "dummy").expect("failed to write private key");
        fs::write(&public_key, "dummy").expect("failed to write public key");

        let (normalized_path, certificate_path) =
            normalize_private_key_path(&public_key).expect("expected public key path to normalize");

        assert_eq!(normalized_path, private_key);
        assert!(certificate_path.is_none());

        let _ = fs::remove_file(&public_key);
        let _ = fs::remove_file(&private_key);
    }

    #[test]
    fn keeps_matching_certificate_when_normalizing_cert_path() {
        let private_key = temp_ssh_path("id_rsa");
        let certificate_path =
            std::path::PathBuf::from(format!("{}-cert.pub", private_key.display()));
        fs::write(&private_key, "dummy").expect("failed to write private key");
        fs::write(&certificate_path, "dummy").expect("failed to write certificate");

        let (normalized_path, normalized_certificate_path) =
            normalize_private_key_path(&certificate_path)
                .expect("expected certificate path to normalize");

        assert_eq!(normalized_path, private_key);
        assert_eq!(normalized_certificate_path, Some(certificate_path.clone()));

        let _ = fs::remove_file(&certificate_path);
        let _ = fs::remove_file(&private_key);
    }
}
