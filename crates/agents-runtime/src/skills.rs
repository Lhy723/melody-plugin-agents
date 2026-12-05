//! Skills 扫描、安装、启停与索引。
//!
//! 扫描根默认是 `~/.claude/skills`、`~/.codex/skills` 与本插件的托管目录
//! `<config>/skills`；任何含 `SKILL.md` 的目录都算一个技能。`SKILL.md` 的
//! frontmatter 只取三样东西（`name` / `description` / `version`），其余字段原样忽略
//! ——我们不做 Skill 运行时，只做清单管理（docs/07 §3.14）。
//!
//! 索引写在 `<config>/skills.json`：`{"version":1,"skills":[…]}`。安装是**复制**
//! 而不是软链（插件目录可能被宿主整体搬走），冲突策略由调用方显式指定。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{RuntimeError, RuntimeResult};

/// 索引文件版本。
pub const SKILL_INDEX_VERSION: u32 = 1;

/// 技能 frontmatter。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    /// 技能名（同时是目录名与去重键）。
    pub name: String,
    /// 一句话描述。
    pub description: String,
    /// 版本（可缺省）。
    pub version: Option<String>,
}

/// 一条已收录的技能。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRecord {
    /// 技能名。
    pub name: String,
    /// 描述。
    pub description: String,
    /// 版本。
    pub version: Option<String>,
    /// 原始来源目录（安装/扫描时的位置）。
    pub source_dir: PathBuf,
    /// 当前生效目录（托管安装是 `<config>/skills/<name>`，扫描是原目录）。
    pub installed_dir: PathBuf,
    /// 是否启用。
    pub enabled: bool,
    /// 来源标签（扫描根的展示名，或 `"install"`）。
    pub origin: String,
    /// 最后更新时间（毫秒时间戳）。
    pub updated_at_ms: i64,
}

/// 解析/扫描过程中发现的问题（不致命，收集给 UI 展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanIssue {
    /// 出问题的路径。
    pub path: PathBuf,
    /// 中文原因。
    pub reason: String,
}

/// 一次扫描的统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    /// 看到的 `SKILL.md` 数量。
    pub scanned: usize,
    /// 新增数量。
    pub added: usize,
    /// 更新数量。
    pub updated: usize,
    /// 无法解析的条目。
    pub errors: Vec<ScanIssue>,
}

/// 安装时的同名冲突策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// 已存在就跳过，直接返回现有条目。
    Skip,
    /// 覆盖（先删后拷）。
    Overwrite,
    /// 自动改名为 `<name>-2`、`<name>-3`…
    Rename,
}

/// 索引文件结构。
#[derive(Debug, Serialize, Deserialize)]
struct SkillIndex {
    version: u32,
    skills: Vec<SkillRecord>,
}

/// 技能仓库。
pub struct SkillsRegistry {
    managed_dir: PathBuf,
    index_path: PathBuf,
    roots: Vec<PathBuf>,
    skills: BTreeMap<String, SkillRecord>,
}

impl SkillsRegistry {
    /// 用显式扫描根构造（不读盘）。
    pub fn new(config_dir: &Path, roots: Vec<PathBuf>) -> Self {
        let managed_dir = config_dir.join("skills");
        Self {
            index_path: config_dir.join("skills.json"),
            managed_dir,
            roots,
            skills: BTreeMap::new(),
        }
    }

    /// 默认扫描根：`~/.claude/skills`、`~/.codex/skills` + 托管目录。
    ///
    /// 插件自带的技能目录（例如 `<plugin_dir>/skills`）用 [`SkillsRegistry::with_root`]
    /// 追加；daemon 掌握插件目录，本 crate 不去猜。
    pub fn with_default_roots(config_dir: &Path) -> Self {
        let mut roots = Vec::new();
        if let Some(home) = home_dir() {
            roots.push(home.join(".claude").join("skills"));
            roots.push(home.join(".codex").join("skills"));
        }
        let managed = config_dir.join("skills");
        roots.push(managed);
        Self::new(config_dir, roots)
    }

    /// 追加一个扫描根（例如插件自带 skills 目录）。
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.roots.push(root.into());
        self
    }

    /// 托管目录。
    pub fn managed_dir(&self) -> &Path {
        &self.managed_dir
    }

    /// 索引文件路径。
    pub fn index_path(&self) -> &Path {
        &self.index_path
    }

    /// 当前扫描根。
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// 读取 `skills.json`（不存在视为空索引）。
    pub fn load(&mut self) -> RuntimeResult<()> {
        if !self.index_path.exists() {
            self.skills.clear();
            return Ok(());
        }
        let text = fs::read_to_string(&self.index_path)?;
        let index: SkillIndex = serde_json::from_str(&text).map_err(|error| {
            RuntimeError::skill(format!(
                "skills.json 解析失败（{}）：{error}",
                self.index_path.display()
            ))
        })?;
        if index.version != SKILL_INDEX_VERSION {
            // 版本不认识时保守处理：只按当前版本理解，不静默丢数据。
            return Err(RuntimeError::skill(format!(
                "skills.json 版本 {} 不受支持（当前 {SKILL_INDEX_VERSION}）",
                index.version
            )));
        }
        self.skills = index
            .skills
            .into_iter()
            .map(|record| (record.name.clone(), record))
            .collect();
        Ok(())
    }

    /// 写回 `skills.json`。
    pub fn save(&self) -> RuntimeResult<()> {
        if let Some(parent) = self.index_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let index = SkillIndex {
            version: SKILL_INDEX_VERSION,
            skills: self.skills.values().cloned().collect(),
        };
        let text = serde_json::to_string_pretty(&index)?;
        fs::write(&self.index_path, text)?;
        Ok(())
    }

    /// 扫描全部根目录，把发现的技能并入索引。
    pub fn scan(&mut self) -> RuntimeResult<ScanReport> {
        let mut report = ScanReport::default();
        let mut seen_in_scan: Vec<(PathBuf, SkillFrontmatter)> = Vec::new();
        for root in &self.roots {
            if !root.is_dir() {
                continue;
            }
            for entry in WalkDir::new(root)
                .max_depth(3)
                .follow_links(false)
                .into_iter()
                .filter_map(Result::ok)
            {
                if entry.file_type().is_dir() {
                    continue;
                }
                if entry.file_name().to_string_lossy() != "SKILL.md" {
                    continue;
                }
                report.scanned += 1;
                let Some(skill_dir) = entry.path().parent() else {
                    continue;
                };
                match read_frontmatter(entry.path()) {
                    Ok(frontmatter) => {
                        seen_in_scan.push((skill_dir.to_path_buf(), frontmatter));
                    }
                    Err(error) => report.errors.push(ScanIssue {
                        path: entry.path().to_path_buf(),
                        reason: error.to_string(),
                    }),
                }
            }
        }

        let now = now_ms();
        for (dir, frontmatter) in seen_in_scan {
            if let Some(existing) = self.skills.get(&frontmatter.name) {
                if existing.installed_dir != dir && existing.source_dir != dir {
                    // 同名不同源：保留先到的，把后来者报给 UI（不静默覆盖用户状态）。
                    report.errors.push(ScanIssue {
                        path: dir,
                        reason: format!(
                            "同名技能 `{}` 已存在于 {}，本次跳过",
                            frontmatter.name,
                            existing.installed_dir.display()
                        ),
                    });
                    continue;
                }
                let mut updated = existing.clone();
                updated.description = frontmatter.description;
                updated.version = frontmatter.version;
                updated.updated_at_ms = now;
                self.skills.insert(updated.name.clone(), updated);
                report.updated += 1;
                continue;
            }
            let origin = root_label(&dir, &self.roots);
            let record = SkillRecord {
                name: frontmatter.name.clone(),
                description: frontmatter.description,
                version: frontmatter.version,
                source_dir: dir.clone(),
                installed_dir: dir,
                enabled: true,
                origin,
                updated_at_ms: now,
            };
            self.skills.insert(record.name.clone(), record);
            report.added += 1;
        }
        self.save()?;
        Ok(report)
    }

    /// 全部技能（按名称排序）。
    pub fn list(&self) -> Vec<&SkillRecord> {
        self.skills.values().collect()
    }

    /// 按名称取一条。
    pub fn get(&self, name: &str) -> Option<&SkillRecord> {
        self.skills.get(name)
    }

    /// 从 `source_dir` 安装到托管目录。
    pub fn install(
        &mut self,
        source_dir: &Path,
        policy: ConflictPolicy,
    ) -> RuntimeResult<SkillRecord> {
        if !source_dir.is_dir() {
            return Err(RuntimeError::not_a_dir(source_dir));
        }
        let manifest = source_dir.join("SKILL.md");
        if !manifest.is_file() {
            return Err(RuntimeError::skill(format!(
                "`{}` 下没有 SKILL.md，无法作为技能安装",
                source_dir.display()
            )));
        }
        let frontmatter = read_frontmatter(&manifest)?;
        validate_dir_name(&frontmatter.name)?;

        let mut target = self.managed_dir.join(&frontmatter.name);
        // 源目录就是目标目录时，Overwrite 会先删掉源：必须拒绝。
        if target.exists() {
            let same = std::fs::canonicalize(source_dir)
                .ok()
                .zip(std::fs::canonicalize(&target).ok())
                .map(|(source, target)| source == target)
                .unwrap_or(false);
            if same {
                return Err(RuntimeError::skill(format!(
                    "`{}` 已经是托管目录，无需重复安装",
                    source_dir.display()
                )));
            }
        }
        if target.exists() {
            match policy {
                ConflictPolicy::Skip => {
                    let record = self
                        .skills
                        .get(&frontmatter.name)
                        .cloned()
                        .unwrap_or_else(|| {
                            let now = now_ms();
                            SkillRecord {
                                name: frontmatter.name.clone(),
                                description: frontmatter.description.clone(),
                                version: frontmatter.version.clone(),
                                source_dir: source_dir.to_path_buf(),
                                installed_dir: target.clone(),
                                enabled: true,
                                origin: "install".to_string(),
                                updated_at_ms: now,
                            }
                        });
                    self.skills.insert(record.name.clone(), record.clone());
                    self.save()?;
                    return Ok(record);
                }
                ConflictPolicy::Overwrite => {
                    fs::remove_dir_all(&target)?;
                }
                ConflictPolicy::Rename => {
                    target = next_free_dir(&self.managed_dir, &frontmatter.name)?;
                }
            }
        }

        fs::create_dir_all(&self.managed_dir)?;
        copy_dir(source_dir, &target)?;
        // 改名安装时记录名必须跟目录名一致，否则两条记录会挤在同一个键上。
        let record_name = target
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(&frontmatter.name)
            .to_string();

        let record = SkillRecord {
            name: record_name,
            description: frontmatter.description,
            version: frontmatter.version,
            source_dir: source_dir.to_path_buf(),
            installed_dir: target,
            enabled: true,
            origin: "install".to_string(),
            updated_at_ms: now_ms(),
        };
        self.skills.insert(record.name.clone(), record.clone());
        self.save()?;
        Ok(record)
    }

    /// 移除一条技能；托管目录会被删除，扫描来的原目录保持不动。
    pub fn remove(&mut self, name: &str) -> RuntimeResult<bool> {
        let Some(record) = self.skills.remove(name) else {
            return Ok(false);
        };
        let managed = record.installed_dir.starts_with(&self.managed_dir);
        if managed && record.installed_dir.exists() {
            fs::remove_dir_all(&record.installed_dir).map_err(|error| {
                RuntimeError::skill(format!(
                    "删除技能目录 `{}` 失败：{error}",
                    record.installed_dir.display()
                ))
            })?;
        }
        self.save()?;
        Ok(true)
    }

    /// 启用/停用（只改索引，不动物理文件）。
    pub fn toggle(&mut self, name: &str, enabled: bool) -> RuntimeResult<bool> {
        let Some(record) = self.skills.get_mut(name) else {
            return Ok(false);
        };
        record.enabled = enabled;
        record.updated_at_ms = now_ms();
        self.save()?;
        Ok(true)
    }
}

/// 解析 `SKILL.md` 的 frontmatter。
pub fn parse_skill_markdown(text: &str) -> RuntimeResult<SkillFrontmatter> {
    let normalized = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = normalized.lines();
    let first = lines.next().unwrap_or_default().trim();
    if first != "---" {
        return Err(RuntimeError::skill(
            "SKILL.md 缺少 frontmatter（首行必须是 `---`）",
        ));
    }
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut version: Option<String> = None;
    let mut current_key: Option<String> = None;
    let mut closed = false;

    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let (key, value) = match trimmed.split_once(':') {
            Some((key, value)) => (key.trim().to_string(), unquote(value.trim())),
            None => {
                if indented {
                    // YAML 折行/块标量的续行：拼到上一个键上。
                    let Some(key) = current_key.clone() else {
                        return Err(RuntimeError::skill(format!(
                            "frontmatter 出现无主的续行：`{trimmed}`"
                        )));
                    };
                    append_value(&key, trimmed, &mut description, &mut name)?;
                    continue;
                }
                return Err(RuntimeError::skill(format!(
                    "frontmatter 行缺少冒号：`{trimmed}`"
                )));
            }
        };
        match key.as_str() {
            "name" => name = Some(value),
            "description" => {
                if value != ">" && value != "|" && !value.is_empty() {
                    description = Some(value);
                }
            }
            "version" => version = Some(value),
            _ => {}
        }
        current_key = Some(key);
    }
    if !closed {
        return Err(RuntimeError::skill("frontmatter 没有闭合的 `---`"));
    }
    let Some(name) = name else {
        return Err(RuntimeError::skill("frontmatter 缺少 name"));
    };
    if name.trim().is_empty() {
        return Err(RuntimeError::skill("frontmatter 的 name 为空"));
    }
    Ok(SkillFrontmatter {
        name: name.trim().to_string(),
        description: description.unwrap_or_default().trim().to_string(),
        version: version.map(|value| value.trim().to_string()),
    })
}

fn append_value(
    key: &str,
    line: &str,
    description: &mut Option<String>,
    name: &mut Option<String>,
) -> RuntimeResult<()> {
    match key {
        "description" => {
            let existing = description.take().unwrap_or_default();
            *description = Some(if existing.is_empty() {
                line.to_string()
            } else {
                format!("{existing} {line}")
            });
            Ok(())
        }
        "name" => {
            let existing = name.take().unwrap_or_default();
            *name = Some(if existing.is_empty() {
                line.to_string()
            } else {
                format!("{existing} {line}")
            });
            Ok(())
        }
        _ => Ok(()),
    }
}

fn unquote(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0] as char;
        let last = bytes[bytes.len() - 1] as char;
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return raw[1..raw.len() - 1].to_string();
        }
    }
    raw.to_string()
}

fn read_frontmatter(path: &Path) -> RuntimeResult<SkillFrontmatter> {
    let text = fs::read_to_string(path)
        .map_err(|error| RuntimeError::skill(format!("读取 `{}` 失败：{error}", path.display())))?;
    parse_skill_markdown(&text)
}

fn validate_dir_name(name: &str) -> RuntimeResult<()> {
    if name.is_empty() || name.len() > 96 {
        return Err(RuntimeError::skill("技能名长度必须在 1..=96 之间"));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(RuntimeError::skill(format!(
            "技能名 `{name}` 含有不安全字符（只允许字母数字与 `- _ .`）"
        )));
    }
    if name == "." || name == ".." {
        return Err(RuntimeError::skill(format!("技能名 `{name}` 非法")));
    }
    Ok(())
}

fn next_free_dir(root: &Path, name: &str) -> RuntimeResult<PathBuf> {
    for suffix in 2..1000u32 {
        let candidate = root.join(format!("{name}-{suffix}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(RuntimeError::skill(format!(
        "`{name}` 的重名副本过多（已尝试 999 个后缀）"
    )))
}

fn copy_dir(source: &Path, target: &Path) -> RuntimeResult<()> {
    fs::create_dir_all(target)?;
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|error| {
            RuntimeError::skill(format!("遍历 `{}` 失败：{error}", source.display()))
        })?;
        let relative = entry
            .path()
            .strip_prefix(source)
            .map_err(|error| RuntimeError::skill(format!("计算相对路径失败：{error}")))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let destination = target.join(relative);
        if entry.file_type().is_symlink() {
            // 符号链接不复制：技能目录应当是自包含的，越界链接会带来安全风险。
            continue;
        }
        if entry.file_type().is_dir() {
            fs::create_dir_all(&destination)?;
        } else {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &destination).map_err(|error| {
                RuntimeError::skill(format!(
                    "复制 `{}` → `{}` 失败：{error}",
                    entry.path().display(),
                    destination.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn root_label(dir: &Path, roots: &[PathBuf]) -> String {
    roots
        .iter()
        .find(|root| dir.starts_with(root))
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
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

    fn write_skill(
        root: &Path,
        dir: &str,
        name: &str,
        description: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let skill_dir = root.join(dir);
        fs::create_dir_all(&skill_dir)?;
        fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\nversion: 1.2.3\n---\n\n正文\n"),
        )?;
        fs::write(skill_dir.join("helper.txt"), "附加文件")?;
        Ok(skill_dir)
    }

    #[test]
    fn scan_finds_three_skills_and_tolerates_bad_frontmatter(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let config = temp.path().join("config");
        let root = temp.path().join("root");
        fs::create_dir_all(&root)?;
        write_skill(&root, "alpha", "alpha", "第一个技能")?;
        write_skill(&root, "beta", "beta", "第二个技能")?;
        write_skill(&root, "gamma", "gamma", "第三个技能")?;
        let broken = root.join("broken");
        fs::create_dir_all(&broken)?;
        fs::write(broken.join("SKILL.md"), "没有 frontmatter 的坏文件\n")?;

        let mut registry = SkillsRegistry::new(&config, vec![root]);
        let report = registry.scan()?;
        assert_eq!(report.scanned, 4);
        assert_eq!(report.added, 3);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].reason.contains("frontmatter"));
        assert!(registry.index_path().exists(), "扫描后必须写出 skills.json");

        let mut reloaded = SkillsRegistry::new(&config, registry.roots().to_vec());
        reloaded.load()?;
        assert_eq!(reloaded.list().len(), 3);
        let alpha = reloaded.get("alpha").ok_or("缺少 alpha")?;
        assert_eq!(alpha.description, "第一个技能");
        assert_eq!(alpha.version.as_deref(), Some("1.2.3"));
        assert!(alpha.enabled);
        Ok(())
    }

    #[test]
    fn install_copies_tree_and_applies_conflict_policy() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let config = temp.path().join("config");
        let source_root = temp.path().join("source");
        fs::create_dir_all(&source_root)?;
        let source = write_skill(&source_root, "demo", "demo-skill", "演示")?;

        let mut registry = SkillsRegistry::new(&config, vec![]);
        let installed = registry.install(&source, ConflictPolicy::Skip)?;
        assert_eq!(installed.name, "demo-skill");
        assert!(installed.installed_dir.join("SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(installed.installed_dir.join("helper.txt"))?,
            "附加文件"
        );

        let skipped = registry.install(&source, ConflictPolicy::Skip)?;
        assert_eq!(skipped.installed_dir, installed.installed_dir);

        let renamed = registry.install(&source, ConflictPolicy::Rename)?;
        assert_eq!(renamed.name, "demo-skill-2");
        assert!(renamed.installed_dir.ends_with("demo-skill-2"));

        fs::write(source.join("helper.txt"), "新内容")?;
        let overwritten = registry.install(&source, ConflictPolicy::Overwrite)?;
        assert_eq!(
            fs::read_to_string(overwritten.installed_dir.join("helper.txt"))?,
            "新内容"
        );
        assert_eq!(registry.list().len(), 2);

        // 把托管目录当源再装一次：Overwrite 会先删源，必须被拒绝。
        let self_install = registry.install(&overwritten.installed_dir, ConflictPolicy::Overwrite);
        let error = self_install.err().ok_or("自安装必须被拒绝")?;
        assert!(error.to_string().contains("无需重复安装"), "实际：{error}");
        assert!(overwritten.installed_dir.join("SKILL.md").is_file());
        Ok(())
    }

    #[test]
    fn toggle_and_remove_persist_to_index() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let config = temp.path().join("config");
        let source_root = temp.path().join("source");
        fs::create_dir_all(&source_root)?;
        let source = write_skill(&source_root, "demo", "demo", "演示")?;

        let mut registry = SkillsRegistry::new(&config, vec![]);
        registry.install(&source, ConflictPolicy::Skip)?;
        assert!(registry.toggle("demo", false)?);
        assert!(!registry.toggle("missing", true)?);

        let mut reloaded = SkillsRegistry::new(&config, vec![]);
        reloaded.load()?;
        assert!(!reloaded.get("demo").ok_or("缺少 demo")?.enabled);

        let installed_dir = reloaded
            .get("demo")
            .ok_or("缺少 demo")?
            .installed_dir
            .clone();
        assert!(installed_dir.is_dir());
        assert!(reloaded.remove("demo")?);
        assert!(!installed_dir.exists(), "托管目录必须被删除");
        assert!(!reloaded.remove("demo")?);
        assert!(reloaded.list().is_empty());
        // 原目录不受影响。
        assert!(source.join("SKILL.md").is_file());
        Ok(())
    }

    #[test]
    fn remove_scanned_skill_keeps_source_directory() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let config = temp.path().join("config");
        let root = temp.path().join("root");
        fs::create_dir_all(&root)?;
        let source = write_skill(&root, "keepme", "keepme", "扫描来的")?;
        let mut registry = SkillsRegistry::new(&config, vec![root]);
        registry.scan()?;
        assert!(registry.remove("keepme")?);
        assert!(source.join("SKILL.md").is_file(), "扫描来源不能被删除");
        Ok(())
    }

    #[test]
    fn frontmatter_parser_is_tolerant_but_strict_where_it_matters(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let parsed = parse_skill_markdown(
            "---\nname: \"quoted-name\"\ndescription: >\n  多行\n  描述\nversion: 2\n---\n正文",
        )?;
        assert_eq!(parsed.name, "quoted-name");
        assert_eq!(parsed.description, "多行 描述");
        assert_eq!(parsed.version.as_deref(), Some("2"));

        let missing = parse_skill_markdown("---\ndescription: 无名字\n---\n")
            .err()
            .ok_or("缺少 name 必须报错")?;
        assert!(missing.to_string().contains("name"));

        let unclosed = parse_skill_markdown("---\nname: a\n")
            .err()
            .ok_or("未闭合必须报错")?;
        assert!(unclosed.to_string().contains("闭合"));

        let bad_name = SkillsRegistry::new(Path::new("/tmp/x"), vec![])
            .install(Path::new("/绝对不存在的技能目录-xyz"), ConflictPolicy::Skip)
            .err()
            .ok_or("不存在的来源必须报错")?;
        assert!(bad_name.to_string().contains("不是目录"));
        Ok(())
    }
}
