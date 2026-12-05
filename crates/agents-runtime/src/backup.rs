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
//! 恢复时用 `ZipArchive::enclosed_name()` 拒绝 `..` / 绝对路径条目（zip slip）。

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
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

        let mut salt = [0u8; SALT_LEN];
        let mut nonce = [0u8; NONCE_LEN];
        let mut rng = OsRng;
        rng.fill_bytes(&mut salt);
        rng.fill_bytes(&mut nonce);

        let key = derive_key(passphrase, &salt, self.kdf)?;
        let created_at_ms = now_ms();
        let header = build_header(&self.kdf, &salt, &nonce, created_at_ms);

        let cipher = XChaCha20Poly1305::new_from_slice(&key)
            .map_err(|error| RuntimeError::Backup(format!("初始化加密器失败：{error}")))?;
        let ciphertext = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &zip_bytes,
                    aad: &header,
                },
            )
            .map_err(|error| RuntimeError::Backup(format!("加密失败：{error}")))?;

        if let Some(parent) = archive.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output = Vec::with_capacity(header.len() + ciphertext.len());
        output.extend_from_slice(&header);
        output.extend_from_slice(&ciphertext);
        std::fs::write(archive, &output)?;

        Ok(BackupReport {
            archive: archive.to_path_buf(),
            files,
            source_bytes,
            archive_bytes: output.len() as u64,
        })
    }

    /// 解密 `archive` 并解压到 `dest_dir`。
    pub fn restore(
        &self,
        archive: &Path,
        dest_dir: &Path,
        passphrase: &str,
    ) -> RuntimeResult<RestoreReport> {
        validate_passphrase(passphrase)?;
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
        let m_cost = read_u32(&bytes, 12)?;
        let t_cost = read_u32(&bytes, 16)?;
        let p_cost = read_u32(&bytes, 20)?;
        let kdf = KdfParams {
            m_cost,
            t_cost,
            p_cost,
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
        let zip_bytes = cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: ciphertext,
                    aad: header,
                },
            )
            .map_err(|_| RuntimeError::Backup("口令错误或备份文件已损坏，无法解密".to_string()))?;

        unzip_directory(&zip_bytes, dest_dir)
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

fn unzip_directory(zip_bytes: &[u8], dest_dir: &Path) -> RuntimeResult<RestoreReport> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    std::fs::create_dir_all(dest_dir)?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        // `enclosed_name` 会拒绝绝对路径、`..` 与盘符跳跃（zip slip）。
        let Some(relative) = entry.enclosed_name() else {
            return Err(RuntimeError::Backup(format!(
                "备份内存在越界路径 `{}`，已拒绝恢复",
                entry.name()
            )));
        };
        if entry.is_dir() {
            std::fs::create_dir_all(dest_dir.join(relative))?;
            continue;
        }
        let target = dest_dir.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buffer = Vec::with_capacity(entry.size() as usize);
        std::io::copy(&mut entry, &mut buffer)?;
        std::fs::write(&target, &buffer)?;
        files += 1;
        bytes = bytes.saturating_add(buffer.len() as u64);
    }
    Ok(RestoreReport { files, bytes })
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
