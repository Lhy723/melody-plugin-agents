//! 加密备份（`.mab`）。
//!
//! 文件格式（所有整数小端）：
//!
//! ```text
//! 偏移  长度  内容
//! 0     10    magic = "MELODYBAK1"
//! 10    2     版本 = 1
//! 12    4     Argon2id m_cost（KiB）
//! 16    4     Argon2id t_cost
//! 20    4     Argon2id p_cost
//! 24    16    salt
//! 40    24    XChaCha20-Poly1305 nonce
//! 64    8     创建时间（毫秒时间戳）
//! 72    …     ciphertext（zip 明文 + 16 字节 tag）
//! ```
//!
//! 头部整体作为 AEAD 的 AAD：改 salt/nonce/参数/时间都会让解密失败，不需要额外签名。
//! 口令经 Argon2id 派生 32 字节密钥；解密失败统一报「口令错误或备份文件已损坏」，
//! 不区分是口令错还是密文被改（避免成为口令校验 oracle）。
//!
//! # 恢复（[`restore_from`]）
//!
//! 恢复是「解一个别人给的压缩包」——最容易出事的入口，所以单独设了硬边界：
//!
//! - **zip slip**：条目名必须能拆成纯相对路径（拒绝绝对路径、`..`、盘符），
//!   符号链接条目直接拒绝，目标位置若已是符号链接也拒绝（防止写到链接指向处）；
//! - **总量**：解压后 ≤ [`MAX_RESTORE_BYTES`]（64 MiB），条目数 ≤ [`MAX_RESTORE_ENTRIES`]；
//!   声明大小与实际写入都校验（中央目录里的 size 可以撒谎）；
//! - **冲突**：默认 [`ConflictPolicy::Refuse`]（目标已存在就整批失败，不悄悄覆盖），
//!   需要覆盖时显式传 [`ConflictPolicy::Overwrite`]。
//!
//! 老的 [`BackupService::restore`] 保持「覆盖 + 不设总量上限」的原行为（内部备份还原用），
//! 新代码走 [`restore_from`]。

use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{RuntimeError, RuntimeResult};

/// 文件头 magic。
pub const BACKUP_MAGIC: &[u8; 10] = b"MELODYBAK1";

/// 当前格式版本。
pub const BACKUP_VERSION: u16 = 1;

/// salt 长度。
pub const SALT_LEN: usize = 16;

/// nonce 长度（XChaCha20 用 24 字节）。
pub const NONCE_LEN: usize = 24;

/// 固定头长度。
pub const HEADER_LEN: usize = 10 + 2 + 4 + 4 + 4 + SALT_LEN + NONCE_LEN + 8;

/// 派生密钥长度。
const KEY_LEN: usize = 32;

/// 默认 Argon2id 内存成本（KiB）≈ 19 MiB。
pub const DEFAULT_M_COST: u32 = 19_456;

/// 默认迭代次数。
pub const DEFAULT_T_COST: u32 = 2;

/// 默认并行度。
pub const DEFAULT_P_COST: u32 = 1;

/// 解密时允许的最大内存成本（KiB）：防止恶意文件让我们分配 4 GiB。
pub const MAX_M_COST: u32 = 1_048_576;

/// 单次恢复允许解压出的总字节数（64 MiB）。
pub const MAX_RESTORE_BYTES: u64 = 64 * 1024 * 1024;

/// 单次恢复允许的 zip 条目数。
pub const MAX_RESTORE_ENTRIES: usize = 256;

/// 恢复时对「目标文件已存在」的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// 目标已存在就报错（默认）：恢复应该铺进空目录，不能悄悄覆盖用户数据。
    Refuse,
    /// 覆盖已有文件。
    Overwrite,
}

impl ConflictPolicy {
    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Overwrite => "overwrite",
        }
    }
}

/// Argon2id 参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    /// 内存成本（KiB）。
    pub m_cost: u32,
    /// 迭代次数。
    pub t_cost: u32,
    /// 并行度。
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        Self {
            m_cost: DEFAULT_M_COST,
            t_cost: DEFAULT_T_COST,
            p_cost: DEFAULT_P_COST,
        }
    }
}

impl KdfParams {
    /// 校验参数是否在安全且可承受的范围内。
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.m_cost < 8 || self.m_cost > MAX_M_COST {
            return Err(RuntimeError::Backup(format!(
                "Argon2 m_cost 必须在 8..={MAX_M_COST} KiB 之间（实际 {}）",
                self.m_cost
            )));
        }
        if self.t_cost == 0 || self.t_cost > 16 {
            return Err(RuntimeError::Backup(format!(
                "Argon2 t_cost 必须在 1..=16 之间（实际 {}）",
                self.t_cost
            )));
        }
        if self.p_cost == 0 || self.p_cost > 4 {
            return Err(RuntimeError::Backup(format!(
                "Argon2 p_cost 必须在 1..=4 之间（实际 {}）",
                self.p_cost
            )));
        }
        Ok(())
    }
}

/// 备份结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    /// 产物路径。
    pub archive: PathBuf,
    /// 打包的文件数。
    pub files: usize,
    /// 明文总字节。
    pub source_bytes: u64,
    /// 产物总字节（含头）。
    pub archive_bytes: u64,
}

/// 恢复结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    /// 恢复的文件数。
    pub files: usize,
    /// 恢复的字节数。
    pub bytes: u64,
}

/// 只读取文件头得到的元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupHeader {
    /// 格式版本。
    pub version: u16,
    /// 创建时间（毫秒时间戳）。
    pub created_at_ms: i64,
    /// KDF 参数。
    pub kdf: KdfParams,
    /// 文件总字节。
    pub archive_bytes: u64,
}

/// 备份/恢复服务。
#[derive(Debug, Clone, Copy)]
pub struct BackupService {
    kdf: KdfParams,
}

impl BackupService {
    /// 默认参数（19 MiB / 2 轮）。
    pub fn new() -> Self {
        Self {
            kdf: KdfParams::default(),
        }
    }

    /// 自定义 KDF 参数（测试用低参数，生产别低于默认值）。
    pub fn with_kdf(kdf: KdfParams) -> Self {
        Self { kdf }
    }

    /// 当前参数。
    pub fn kdf(&self) -> KdfParams {
        self.kdf
    }

    /// 打包并加密 `source_dir` 到 `archive`。
    pub fn create(
        &self,
        source_dir: &Path,
        archive: &Path,
        passphrase: &str,
    ) -> RuntimeResult<BackupReport> {
        validate_passphrase(passphrase)?;
        if !source_dir.is_dir() {
            return Err(RuntimeError::not_a_dir(source_dir));
        }
        self.kdf.validate()?;

        let (zip_bytes, files, source_bytes) = zip_directory(source_dir)?;
        let output = encrypt_zip(&zip_bytes, passphrase, self.kdf)?;

        if let Some(parent) = archive.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(archive, &output)?;

        Ok(BackupReport {
            archive: archive.to_path_buf(),
            files,
            source_bytes,
            archive_bytes: output.len() as u64,
        })
    }

    /// 解密 `archive` 并解压到 `dest_dir`。
    ///
    /// 内部还原用的老入口：保持「覆盖已有文件、不设总量上限」的原行为。
    /// 面对用户提供的 `.mab` 请用 [`restore_from`]（默认拒绝冲突 + 64 MiB / 256 条上限）。
    pub fn restore(
        &self,
        archive: &Path,
        dest_dir: &Path,
        passphrase: &str,
    ) -> RuntimeResult<RestoreReport> {
        validate_passphrase(passphrase)?;
        let zip_bytes = decrypt_archive(archive, passphrase)?;
        unzip_with_limits(
            &zip_bytes,
            dest_dir,
            &UnzipOptions {
                policy: ConflictPolicy::Overwrite,
                max_bytes: None,
                max_entries: None,
            },
        )
    }

    /// 只读文件头（不需要口令，也不把整份密文读进内存）。
    pub fn inspect(&self, archive: &Path) -> RuntimeResult<BackupHeader> {
        use std::io::Read;
        let total_bytes = std::fs::metadata(archive)?.len();
        let mut file = std::fs::File::open(archive)?;
        let mut bytes = vec![0u8; HEADER_LEN];
        file.read_exact(&mut bytes).map_err(|_| {
            RuntimeError::Backup(format!(
                "`{}` 太小，不是有效的 .mab 备份",
                archive.display()
            ))
        })?;
        if &bytes[0..10] != BACKUP_MAGIC {
            return Err(RuntimeError::Backup(format!(
                "`{}` 的 magic 不匹配，不是 .mab 备份",
                archive.display()
            )));
        }
        let version = u16::from_le_bytes([bytes[10], bytes[11]]);
        let kdf = KdfParams {
            m_cost: read_u32(&bytes, 12)?,
            t_cost: read_u32(&bytes, 16)?,
            p_cost: read_u32(&bytes, 20)?,
        };
        let created_at_ms = read_i64(&bytes, 24 + SALT_LEN + NONCE_LEN)?;
        Ok(BackupHeader {
            version,
            created_at_ms,
            kdf,
            archive_bytes: total_bytes,
        })
    }
}

impl Default for BackupService {
    fn default() -> Self {
        Self::new()
    }
}

/// 从加密备份恢复到 `dest`：解密 → 校验头 → 逐条解压。
///
/// - 默认 [`ConflictPolicy::Refuse`]：目标已有同名文件就报错，绝不悄悄覆盖；
/// - 解压总量 ≤ [`MAX_RESTORE_BYTES`]、条目 ≤ [`MAX_RESTORE_ENTRIES`]；
/// - 拒绝绝对路径/`..`/符号链接条目（zip slip）。
///
/// 需要覆盖已有文件时用 [`restore_from_with`]。
pub fn restore_from(archive: &Path, passphrase: &str, dest: &Path) -> RuntimeResult<RestoreReport> {
    restore_from_with(archive, passphrase, dest, ConflictPolicy::Refuse)
}

/// 同 [`restore_from`]，但可以指定冲突策略。
pub fn restore_from_with(
    archive: &Path,
    passphrase: &str,
    dest: &Path,
    policy: ConflictPolicy,
) -> RuntimeResult<RestoreReport> {
    validate_passphrase(passphrase)?;
    let zip_bytes = decrypt_archive(archive, passphrase)?;
    unzip_with_limits(
        &zip_bytes,
        dest,
        &UnzipOptions {
            policy,
            max_bytes: Some(MAX_RESTORE_BYTES),
            max_entries: Some(MAX_RESTORE_ENTRIES),
        },
    )
}

/// 解压约束（`None` 表示不限制，老入口 `restore` 用）。
struct UnzipOptions {
    policy: ConflictPolicy,
    max_bytes: Option<u64>,
    max_entries: Option<usize>,
}

/// 生成一个完整的 `.mab` 字节流（头 + 密文）。
fn encrypt_zip(zip_bytes: &[u8], passphrase: &str, kdf: KdfParams) -> RuntimeResult<Vec<u8>> {
    kdf.validate()?;
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    let mut rng = OsRng;
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut nonce);

    let key = derive_key(passphrase, &salt, kdf)?;
    let created_at_ms = now_ms();
    let header = build_header(&kdf, &salt, &nonce, created_at_ms);

    let cipher = XChaCha20Poly1305::new_from_slice(&key)
        .map_err(|error| RuntimeError::Backup(format!("初始化加密器失败：{error}")))?;
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: zip_bytes,
                aad: &header,
            },
        )
        .map_err(|error| RuntimeError::Backup(format!("加密失败：{error}")))?;

    let mut output = Vec::with_capacity(header.len() + ciphertext.len());
    output.extend_from_slice(&header);
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

/// 解密 `.mab`，返回内层 zip 明文字节；头部的 magick/版本/KDF 参数都在这里校验。
fn decrypt_archive(archive: &Path, passphrase: &str) -> RuntimeResult<Vec<u8>> {
    let bytes = std::fs::read(archive)?;
    if bytes.len() < HEADER_LEN {
        return Err(RuntimeError::Backup(format!(
            "`{}` 不是有效的 .mab 备份（长度 {} 小于头长度 {HEADER_LEN}）",
            archive.display(),
            bytes.len()
        )));
    }
    if &bytes[0..10] != BACKUP_MAGIC {
        return Err(RuntimeError::Backup(format!(
            "`{}` 的 magic 不匹配，不是 .mab 备份",
            archive.display()
        )));
    }
    let version = u16::from_le_bytes([bytes[10], bytes[11]]);
    if version != BACKUP_VERSION {
        return Err(RuntimeError::Backup(format!(
            "备份格式版本 {version} 不受支持（当前 {BACKUP_VERSION}）"
        )));
    }
    let kdf = KdfParams {
        m_cost: read_u32(&bytes, 12)?,
        t_cost: read_u32(&bytes, 16)?,
        p_cost: read_u32(&bytes, 20)?,
    };
    kdf.validate()?;
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&bytes[24..24 + SALT_LEN]);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&bytes[24 + SALT_LEN..24 + SALT_LEN + NONCE_LEN]);

    let header = &bytes[..HEADER_LEN];
    let ciphertext = &bytes[HEADER_LEN..];
    let key = derive_key(passphrase, &salt, kdf)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&key)
        .map_err(|error| RuntimeError::Backup(format!("初始化解密器失败：{error}")))?;
    cipher
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: ciphertext,
                aad: header,
            },
        )
        .map_err(|_| RuntimeError::Backup("口令错误或备份文件已损坏，无法解密".to_string()))
}

fn validate_passphrase(passphrase: &str) -> RuntimeResult<()> {
    if passphrase.is_empty() {
        return Err(RuntimeError::Backup("备份口令不能为空".to_string()));
    }
    if passphrase.chars().count() < 6 {
        return Err(RuntimeError::Backup(
            "备份口令至少 6 个字符（本机加密也建议用长口令）".to_string(),
        ));
    }
    Ok(())
}

fn build_header(
    kdf: &KdfParams,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
    created_at_ms: i64,
) -> Vec<u8> {
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(BACKUP_MAGIC);
    header.extend_from_slice(&BACKUP_VERSION.to_le_bytes());
    header.extend_from_slice(&kdf.m_cost.to_le_bytes());
    header.extend_from_slice(&kdf.t_cost.to_le_bytes());
    header.extend_from_slice(&kdf.p_cost.to_le_bytes());
    header.extend_from_slice(salt);
    header.extend_from_slice(nonce);
    header.extend_from_slice(&created_at_ms.to_le_bytes());
    header
}

fn derive_key(passphrase: &str, salt: &[u8], kdf: KdfParams) -> RuntimeResult<Vec<u8>> {
    let params = Params::new(kdf.m_cost, kdf.t_cost, kdf.p_cost, Some(KEY_LEN))
        .map_err(|error| RuntimeError::Backup(format!("Argon2 参数非法：{error}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = vec![0u8; KEY_LEN];
    argon
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|error| RuntimeError::Backup(format!("派生密钥失败：{error}")))?;
    Ok(key)
}

fn zip_directory(source_dir: &Path) -> RuntimeResult<(Vec<u8>, usize, u64)> {
    let mut entries: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in WalkDir::new(source_dir).follow_links(false) {
        let entry = entry.map_err(|error| {
            RuntimeError::Backup(format!("遍历 `{}` 失败：{error}", source_dir.display()))
        })?;
        if !entry.file_type().is_file() {
            // 目录不单独打包（解压时按文件路径自动建目录）；符号链接跳过，避免越界。
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(source_dir)
            .map_err(|error| RuntimeError::Backup(format!("计算相对路径失败：{error}")))?;
        let name = relative.to_string_lossy().replace('\\', "/");
        let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        entries.push((name, entry.path().to_path_buf(), size));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut source_bytes = 0u64;
    for (name, path, size) in &entries {
        writer.start_file(name.clone(), options)?;
        let data = std::fs::read(path)?;
        writer.write_all(&data)?;
        source_bytes = source_bytes.saturating_add(*size);
    }
    let cursor = writer.finish()?;
    Ok((cursor.into_inner(), entries.len(), source_bytes))
}

/// 解压 zip 到 `dest_dir`，按 [`UnzipOptions`] 做越界/配额/冲突检查。
fn unzip_with_limits(
    zip_bytes: &[u8],
    dest_dir: &Path,
    options: &UnzipOptions,
) -> RuntimeResult<RestoreReport> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    if let Some(max_entries) = options.max_entries {
        if archive.len() > max_entries {
            return Err(RuntimeError::Backup(format!(
                "备份内有 {} 个条目，超过恢复上限 {max_entries}",
                archive.len()
            )));
        }
    }
    std::fs::create_dir_all(dest_dir)?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().to_string();
        // 条目名先过一遍「纯相对路径」检查（绝对路径 / `..` / 盘符一律拒绝）。
        let relative = safe_relative_path(&name)?;
        if entry.is_dir() {
            std::fs::create_dir_all(dest_dir.join(relative))?;
            continue;
        }
        if is_symlink_mode(entry.unix_mode()) {
            return Err(RuntimeError::Backup(format!(
                "备份内的 `{name}` 是符号链接条目，已拒绝恢复"
            )));
        }
        if let Some(max_bytes) = options.max_bytes {
            // 先看中央目录声明的大小（恶意包最常见的手法就是写小 size 再灌大内容）。
            if bytes.saturating_add(entry.size()) > max_bytes {
                return Err(RuntimeError::Backup(format!(
                    "备份解压后超过 {max_bytes} 字节上限，已拒绝恢复"
                )));
            }
        }
        let target = dest_dir.join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // 注意用 `symlink_metadata`：`exists()` 会跟随符号链接，看不出目标是链接本身。
        if let Ok(metadata) = std::fs::symlink_metadata(&target) {
            if metadata.file_type().is_symlink() {
                // 目标已经是符号链接：写进去会落到链接指向的位置，等于绕过 dest 边界。
                return Err(RuntimeError::Backup(format!(
                    "恢复目标 `{}` 是符号链接，已拒绝写入",
                    target.display()
                )));
            }
            if options.policy == ConflictPolicy::Refuse {
                return Err(RuntimeError::Backup(format!(
                    "恢复目标 `{}` 已存在（默认不覆盖；需要覆盖请显式选择）",
                    target.display()
                )));
            }
        }
        // 剩余配额：没有上限时给 `u64::MAX`（读端同样用 take 包一层）。
        let budget = options
            .max_bytes
            .map(|max_bytes| max_bytes.saturating_sub(bytes))
            .unwrap_or(u64::MAX);
        // 预分配按声明大小但封顶：中央目录里的 size 可以撒谎（写 u64::MAX），
        // 不能照着它 `with_capacity`，否则一行声明就能让我们 OOM。
        let reserve = entry.size().min(budget).min(8 * 1024 * 1024) as usize;
        let mut buffer = Vec::with_capacity(reserve);
        // 读端也按剩余配额截断：真实内容超限要立刻停，而不是先吃满内存再判断。
        let mut limited = (&mut entry).take(budget.saturating_add(1));
        std::io::copy(&mut limited, &mut buffer)?;
        let written = buffer.len() as u64;
        if let Some(max_bytes) = options.max_bytes {
            // 再核一次实际字节：声明 size 可以撒谎，配额必须按真实写入量算。
            if written > budget || bytes.saturating_add(written) > max_bytes {
                return Err(RuntimeError::Backup(format!(
                    "备份解压后超过 {max_bytes} 字节上限，已拒绝恢复"
                )));
            }
        }
        std::fs::write(&target, &buffer)?;
        files += 1;
        bytes = bytes.saturating_add(written);
    }
    Ok(RestoreReport { files, bytes })
}

/// 把 zip 条目名解析成「只会落在 dest 里」的相对路径。
///
/// 拒绝：空名、绝对路径、`..`、根/盘符前缀；`.` 直接忽略（`./a.txt` 与 `a.txt` 等价）。
fn safe_relative_path(name: &str) -> RuntimeResult<PathBuf> {
    let raw = Path::new(name);
    let absolute = raw.is_absolute()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.starts_with("//");
    if name.is_empty() || absolute {
        return Err(RuntimeError::Backup(format!(
            "备份内存在越界路径 `{name}`，已拒绝恢复"
        )));
    }
    let mut relative = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            // ParentDir（`..`）、RootDir、Windows 盘符前缀都不允许。
            _ => {
                return Err(RuntimeError::Backup(format!(
                    "备份内存在越界路径 `{name}`，已拒绝恢复"
                )))
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(RuntimeError::Backup(format!(
            "备份内存在空路径条目 `{name}`，已拒绝恢复"
        )));
    }
    Ok(relative)
}

/// Unix mode 是不是符号链接（`S_IFLNK`）；zip 的 Unix 扩展字段缺失时视为普通文件。
fn is_symlink_mode(mode: Option<u32>) -> bool {
    const FILE_TYPE_MASK: u32 = 0o170_000;
    const SYMLINK_TYPE: u32 = 0o120_000;
    match mode {
        Some(mode) => mode & FILE_TYPE_MASK == SYMLINK_TYPE,
        None => false,
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> RuntimeResult<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| RuntimeError::Backup("备份头被截断".to_string()))?;
    let mut array = [0u8; 4];
    array.copy_from_slice(slice);
    Ok(u32::from_le_bytes(array))
}

fn read_i64(bytes: &[u8], offset: usize) -> RuntimeResult<i64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| RuntimeError::Backup("备份头被截断".to_string()))?;
    let mut array = [0u8; 8];
    array.copy_from_slice(slice);
    Ok(i64::from_le_bytes(array))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn fast_service() -> BackupService {
        BackupService::with_kdf(KdfParams {
            m_cost: 1024,
            t_cost: 1,
            p_cost: 1,
        })
    }

    fn seed(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        std::fs::create_dir_all(dir.join("config/nested"))?;
        std::fs::write(dir.join("config/app.toml"), "name = \"melody.agents\"\n")?;
        std::fs::write(dir.join("config/nested/notes.md"), "备份内容")?;
        Ok(())
    }

    #[test]
    fn roundtrip_restores_files_and_header() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source");
        seed(&source)?;
        let archive = temp.path().join("backup.mab");
        let service = fast_service();
        let report = service.create(&source, &archive, "正确口令-123")?;
        assert_eq!(report.files, 2);
        assert!(report.archive_bytes > HEADER_LEN as u64);

        let header = service.inspect(&archive)?;
        assert_eq!(header.version, BACKUP_VERSION);
        assert_eq!(header.kdf, service.kdf());
        assert!(header.created_at_ms > 0);

        let dest = temp.path().join("restored");
        let restored = service.restore(&archive, &dest, "正确口令-123")?;
        assert_eq!(restored.files, 2);
        assert_eq!(
            std::fs::read_to_string(dest.join("config/app.toml"))?,
            "name = \"melody.agents\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("config/nested/notes.md"))?,
            "备份内容"
        );
        Ok(())
    }

    #[test]
    fn wrong_passphrase_fails() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source");
        seed(&source)?;
        let archive = temp.path().join("backup.mab");
        let service = fast_service();
        service.create(&source, &archive, "正确口令-123")?;
        let error = service
            .restore(&archive, &temp.path().join("out"), "错误口令-456")
            .err()
            .ok_or("错误口令必须失败")?;
        assert!(error.to_string().contains("口令错误"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn tampering_is_detected() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source");
        seed(&source)?;
        let archive = temp.path().join("backup.mab");
        let service = fast_service();
        service.create(&source, &archive, "正确口令-123")?;
        let mut bytes = std::fs::read(&archive)?;
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&archive, &bytes)?;
        let error = service
            .restore(&archive, &temp.path().join("out"), "正确口令-123")
            .err()
            .ok_or("篡改必须被发现")?;
        assert!(error.to_string().contains("已损坏"), "实际：{error}");

        // 改头（KDF 参数）同样会失败：头部是 AAD。
        let mut bytes = std::fs::read(&archive)?;
        bytes[12] = bytes[12].wrapping_add(1);
        std::fs::write(&archive, &bytes)?;
        assert!(service
            .restore(&archive, &temp.path().join("out2"), "正确口令-123")
            .is_err());
        Ok(())
    }

    #[test]
    fn empty_directory_backup_roundtrips() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("empty");
        std::fs::create_dir_all(&source)?;
        let archive = temp.path().join("empty.mab");
        let service = fast_service();
        let report = service.create(&source, &archive, "空目录口令啊")?;
        assert_eq!(report.files, 0);
        let dest = temp.path().join("restored");
        let restored = service.restore(&archive, &dest, "空目录口令啊")?;
        assert_eq!(restored.files, 0);
        assert!(dest.is_dir());
        Ok(())
    }

    // ── restore_from ───────────────────────────────────────────────────────

    /// 手搓一个 zip：`(条目名, 内容, unix_mode)`，用来构造恶意/超大备份。
    fn craft_zip(
        entries: &[(&str, &[u8], Option<u32>)],
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data, mode) in entries {
            let mut options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            if let Some(mode) = mode {
                options = options.unix_permissions(*mode);
            }
            writer.start_file(*name, options)?;
            writer.write_all(data)?;
        }
        Ok(writer.finish()?.into_inner())
    }

    /// 把给定 zip 明文加密成 `.mab` 落盘。
    fn write_archive(
        path: &Path,
        zip_bytes: &[u8],
        passphrase: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = encrypt_zip(zip_bytes, passphrase, fast_service().kdf())?;
        std::fs::write(path, bytes)?;
        Ok(())
    }

    #[test]
    fn restore_from_roundtrips_and_handles_conflicts() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source");
        seed(&source)?;
        let archive = temp.path().join("backup.mab");
        let service = fast_service();
        service.create(&source, &archive, "正确口令-123")?;

        let dest = temp.path().join("restored");
        let report = restore_from(&archive, "正确口令-123", &dest)?;
        assert_eq!(report.files, 2);
        assert!(report.bytes > 0);
        assert_eq!(
            std::fs::read_to_string(dest.join("config/app.toml"))?,
            "name = \"melody.agents\"\n"
        );

        // 篡改目标目录里的内容：默认策略必须拒绝，而不是把改动悄悄盖掉。
        std::fs::write(dest.join("config/app.toml"), "tampered\n")?;
        let error = restore_from(&archive, "正确口令-123", &dest)
            .err()
            .ok_or("已存在的目标必须拒绝")?;
        let message = error.to_string();
        assert!(message.contains("已存在"), "实际：{message}");
        assert!(message.contains("app.toml"), "实际：{message}");
        assert_eq!(
            std::fs::read_to_string(dest.join("config/app.toml"))?,
            "tampered\n",
            "拒绝时不能留下半截写入"
        );

        // 显式 Overwrite 才允许覆盖，内容回到备份里的版本。
        let overwritten =
            restore_from_with(&archive, "正确口令-123", &dest, ConflictPolicy::Overwrite)?;
        assert_eq!(overwritten.files, 2);
        assert_eq!(
            std::fs::read_to_string(dest.join("config/app.toml"))?,
            "name = \"melody.agents\"\n"
        );
        Ok(())
    }

    #[test]
    fn restore_from_rejects_wrong_passphrase_and_broken_header(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let source = temp.path().join("source");
        seed(&source)?;
        let archive = temp.path().join("backup.mab");
        fast_service().create(&source, &archive, "正确口令-123")?;

        let error = restore_from(&archive, "错误口令-456", &temp.path().join("out"))
            .err()
            .ok_or("错误口令必须失败")?;
        assert!(error.to_string().contains("口令错误"), "实际：{error}");

        // 改一个字节的密文：AEAD 必须发现。
        let mut bytes = std::fs::read(&archive)?;
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&archive, &bytes)?;
        let error = restore_from(&archive, "正确口令-123", &temp.path().join("out2"))
            .err()
            .ok_or("篡改必须被发现")?;
        assert!(error.to_string().contains("已损坏"), "实际：{error}");
        Ok(())
    }

    #[test]
    fn restore_from_rejects_zip_slip_entries() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let archive = temp.path().join("evil.mab");
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest)?;

        for name in ["../evil.txt", "/abs/evil.txt", "a/../../evil.txt", ".."] {
            let zip = craft_zip(&[(name, "逃逸".as_bytes(), None)])?;
            write_archive(&archive, &zip, "足够长的口令")?;
            let error = restore_from(&archive, "足够长的口令", &dest)
                .err()
                .ok_or_else(|| format!("`{name}` 必须被拒绝"))?;
            assert!(
                error.to_string().contains("越界路径"),
                "`{name}` 的错误不对：{error}"
            );
        }
        // 一个合法条目也不能被前面的坏条目带进 dest。
        assert!(!dest.join("evil.txt").exists());
        assert!(!temp.path().join("evil.txt").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn restore_from_rejects_symlink_entries_and_symlink_targets(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let archive = temp.path().join("link.mab");
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(&dest)?;

        // 条目本身是符号链接（zip 里用 0o120777 的 unix mode 标记）：解压出来会变成
        // 指向任意位置的链接。`unix_permissions` 会丢掉高位的文件类型位，得走 `add_symlink`。
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.add_symlink(
            "link",
            "/etc/passwd",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )?;
        let zip = writer.finish()?.into_inner();
        write_archive(&archive, &zip, "足够长的口令")?;
        let error = restore_from(&archive, "足够长的口令", &dest)
            .err()
            .ok_or("符号链接条目必须被拒绝")?;
        assert!(error.to_string().contains("符号链接条目"), "实际：{error}");

        // 目标位置已经是符号链接：即使策略允许覆盖也不能顺着链接写出去。
        let zip = craft_zip(&[("notes.txt", "正常内容".as_bytes(), None)])?;
        write_archive(&archive, &zip, "足够长的口令")?;
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "原始")?;
        std::os::unix::fs::symlink(&outside, dest.join("notes.txt"))?;
        let error = restore_from_with(&archive, "足够长的口令", &dest, ConflictPolicy::Overwrite)
            .err()
            .ok_or("目标是符号链接时必须拒绝")?;
        assert!(error.to_string().contains("符号链接"), "实际：{error}");
        assert_eq!(
            std::fs::read(&outside)?,
            "原始".as_bytes(),
            "不能顺着链接写到 dest 外"
        );
        Ok(())
    }

    #[test]
    fn restore_from_enforces_entry_and_size_quotas() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let archive = temp.path().join("quota.mab");
        let dest = temp.path().join("dest");

        // 条目数超限：257 个空文件。
        let names: Vec<String> = (0..=MAX_RESTORE_ENTRIES)
            .map(|index| format!("f{index}.txt"))
            .collect();
        let entries: Vec<(&str, &[u8], Option<u32>)> = names
            .iter()
            .map(|name| (name.as_str(), b"x".as_slice(), None))
            .collect();
        let zip = craft_zip(&entries)?;
        write_archive(&archive, &zip, "足够长的口令")?;
        let error = restore_from(&archive, "足够长的口令", &dest)
            .err()
            .ok_or("条目数超限必须被拒绝")?;
        assert!(error.to_string().contains("超过恢复上限"), "实际：{error}");

        // 解压后字节超限：Deflated 让 65 MiB 的零在磁盘上只有几十 KB。
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file("huge.bin", options)?;
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..65 {
            writer.write_all(&chunk)?;
        }
        let zip = writer.finish()?.into_inner();
        assert!(
            zip.len() < 1024 * 1024,
            "压缩后应远小于明文（实际 {} 字节）",
            zip.len()
        );
        write_archive(&archive, &zip, "足够长的口令")?;
        let error = restore_from(&archive, "足够长的口令", &dest)
            .err()
            .ok_or("解压总量超限必须被拒绝")?;
        assert!(error.to_string().contains("字节上限"), "实际：{error}");
        assert!(!dest.join("huge.bin").exists());
        Ok(())
    }

    #[test]
    fn invalid_inputs_are_rejected_with_chinese_messages() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = TempDir::new()?;
        let service = fast_service();
        let archive = temp.path().join("x.mab");
        assert!(service.create(temp.path(), &archive, "").is_err());
        assert!(service.create(temp.path(), &archive, "123").is_err());
        assert!(service
            .create(&temp.path().join("missing"), &archive, "足够长的口令")
            .is_err());

        std::fs::write(&archive, b"not-a-backup")?;
        let error = service
            .restore(&archive, &temp.path().join("out"), "足够长的口令")
            .err()
            .ok_or("坏文件必须报错")?;
        assert!(
            error.to_string().contains("不是有效的 .mab"),
            "实际：{error}"
        );

        let mut bytes = std::fs::read(&archive)?;
        bytes.resize(HEADER_LEN, 0);
        bytes[0..10].copy_from_slice(BACKUP_MAGIC);
        bytes[10..12].copy_from_slice(&BACKUP_VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&archive, &bytes)?;
        let error = service
            .restore(&archive, &temp.path().join("out"), "足够长的口令")
            .err()
            .ok_or("非法 KDF 参数必须报错")?;
        assert!(error.to_string().contains("m_cost"), "实际：{error}");
        Ok(())
    }
}
