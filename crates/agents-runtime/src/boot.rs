//! 项目脚手架（Project Boot）。
//!
//! 四个模板都生成**真实可运行**的骨架，不是占位文件：
//!
//! | 模板 | 产物 | 运行方式 |
//! | :--- | :--- | :--- |
//! | `rust-cli` | `Cargo.toml` + `src/main.rs` + `.gitignore` + `README.md` | `cargo run` |
//! | `rust-lib` | `Cargo.toml` + `src/lib.rs`（含一个通过的单测） | `cargo test` |
//! | `node-ts` | `package.json` + `tsconfig.json` + `src/index.ts` | `npm run build && npm start` |
//! | `python` | `pyproject.toml` + `src/<pkg>/main.py` | `python -m <pkg>.main` |
//!
//! `git_init` 打开时会在新目录里 `git init` 并做一次初始提交；git 不存在时**不失败**，
//! 只在结果里标记 `git_initialized = false` 并给一条 warning。目录非空默认拒绝，
//! 只有 `force` 才允许在已有目录里补齐文件。

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::error::{RuntimeError, RuntimeResult};

/// 支持的模板。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TemplateKind {
    /// Rust 命令行程序。
    #[default]
    RustCli,
    /// Rust 库。
    RustLib,
    /// Node + TypeScript。
    NodeTs,
    /// Python 包。
    Python,
}

impl TemplateKind {
    /// 线上标识。
    pub fn id(self) -> &'static str {
        match self {
            Self::RustCli => "rust-cli",
            Self::RustLib => "rust-lib",
            Self::NodeTs => "node-ts",
            Self::Python => "python",
        }
    }

    /// 从标识解析。
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "rust-cli" => Some(Self::RustCli),
            "rust-lib" => Some(Self::RustLib),
            "node-ts" => Some(Self::NodeTs),
            "python" => Some(Self::Python),
            _ => None,
        }
    }

    /// 全部模板（UI 列表用）。
    pub fn all() -> [Self; 4] {
        [Self::RustCli, Self::RustLib, Self::NodeTs, Self::Python]
    }
}

/// 生成参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootOptions {
    /// 父目录（必须已存在）。
    pub parent_dir: PathBuf,
    /// 项目名（同时是目录名）。
    pub name: String,
    /// 模板。
    pub template: TemplateKind,
    /// 是否初始化 git 仓库并提交。
    pub git_init: bool,
    /// 允许在非空目录里补齐。
    pub force: bool,
}

impl BootOptions {
    /// 新建参数（默认不初始化 git、不强制）。
    pub fn new(
        parent_dir: impl Into<PathBuf>,
        name: impl Into<String>,
        template: TemplateKind,
    ) -> Self {
        Self {
            parent_dir: parent_dir.into(),
            name: name.into(),
            template,
            git_init: false,
            force: false,
        }
    }

    /// 打开 git 初始化。
    pub fn with_git(mut self, git_init: bool) -> Self {
        self.git_init = git_init;
        self
    }

    /// 允许非空目录。
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// 目标目录。
    pub fn project_dir(&self) -> PathBuf {
        self.parent_dir.join(&self.name)
    }
}

/// 计划中的一个文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaffoldFile {
    /// 相对项目根的路径（用 `/` 分隔）。
    pub path: String,
    /// 文件内容。
    pub contents: String,
}

/// 创建前的预览计划（dry-run）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScaffoldPlan {
    /// 项目根目录。
    pub project_dir: PathBuf,
    /// 将写入的文件。
    pub files: Vec<ScaffoldFile>,
    /// 是否初始化 git。
    pub git_init: bool,
    /// 将执行的命令（预览用）。
    pub commands: Vec<String>,
}

/// 创建结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootResult {
    /// 项目根目录。
    pub project_dir: PathBuf,
    /// 写入的文件数。
    pub files_written: usize,
    /// git 是否成功初始化并提交。
    pub git_initialized: bool,
    /// 非致命告警（git 缺失、提交失败等）。
    pub warnings: Vec<String>,
}

/// 脚手架生成器（无状态）。
#[derive(Debug, Clone, Copy, Default)]
pub struct BootScaffolder;

impl BootScaffolder {
    /// 新建。
    pub fn new() -> Self {
        Self
    }

    /// 生成预览计划：校验名称与目录，但不写盘。
    pub fn plan(&self, options: &BootOptions) -> RuntimeResult<ScaffoldPlan> {
        let project_dir = options.project_dir();
        prepare(options)?;
        let files = render_files(options);
        let mut commands = Vec::new();
        if options.git_init {
            commands.push("git init".to_string());
            commands.push("git add -A".to_string());
            commands.push("git commit -m \"chore: 初始化项目骨架\"".to_string());
        }
        commands.extend(run_hint(options.template));
        Ok(ScaffoldPlan {
            project_dir,
            files,
            git_init: options.git_init,
            commands,
        })
    }

    /// 真正写盘（可选 git 初始化）。
    pub fn scaffold(&self, options: &BootOptions) -> RuntimeResult<BootResult> {
        let plan = self.plan(options)?;
        std::fs::create_dir_all(&plan.project_dir)?;
        let mut written = 0usize;
        for file in &plan.files {
            let target = plan.project_dir.join(&file.path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if target.exists() && !options.force {
                return Err(RuntimeError::InvalidPath(format!(
                    "文件 `{}` 已存在（需要 force 才能覆盖）",
                    target.display()
                )));
            }
            std::fs::write(&target, &file.contents)?;
            written += 1;
        }

        let mut warnings = Vec::new();
        let git_initialized = if options.git_init {
            match initialize_git(&plan.project_dir) {
                Ok(()) => true,
                Err(message) => {
                    warnings.push(message);
                    false
                }
            }
        } else {
            false
        };

        Ok(BootResult {
            project_dir: plan.project_dir,
            files_written: written,
            git_initialized,
            warnings,
        })
    }
}

fn prepare(options: &BootOptions) -> RuntimeResult<()> {
    validate_name(&options.name)?;
    if !options.parent_dir.is_dir() {
        return Err(RuntimeError::not_a_dir(&options.parent_dir));
    }
    let project_dir = options.project_dir();
    if project_dir.exists() {
        if !project_dir.is_dir() {
            return Err(RuntimeError::InvalidPath(format!(
                "目标路径 `{}` 已存在且不是目录",
                project_dir.display()
            )));
        }
        if !options.force {
            let mut entries = std::fs::read_dir(&project_dir)?;
            if entries.next().is_some() {
                return Err(RuntimeError::InvalidPath(format!(
                    "目录 `{}` 非空；如确认要在其中创建，请打开 force",
                    project_dir.display()
                )));
            }
        }
    }
    Ok(())
}

/// 项目名规则：ASCII 字母开头，后续字母数字与 `- _`，长度 1..=64。
pub fn validate_name(name: &str) -> RuntimeResult<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(RuntimeError::InvalidPath(
            "项目名长度必须在 1..=64 之间".to_string(),
        ));
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(RuntimeError::InvalidPath("项目名不能为空".to_string()));
    };
    if !first.is_ascii_alphabetic() {
        return Err(RuntimeError::InvalidPath(format!(
            "项目名 `{name}` 必须以英文字母开头"
        )));
    }
    for ch in chars {
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')) {
            return Err(RuntimeError::InvalidPath(format!(
                "项目名 `{name}` 只能包含字母、数字与 `- _`"
            )));
        }
    }
    Ok(())
}

fn render_files(options: &BootOptions) -> Vec<ScaffoldFile> {
    match options.template {
        TemplateKind::RustCli => rust_cli_files(&options.name),
        TemplateKind::RustLib => rust_lib_files(&options.name),
        TemplateKind::NodeTs => node_ts_files(&options.name),
        TemplateKind::Python => python_files(&options.name),
    }
}

fn file(path: &str, contents: String) -> ScaffoldFile {
    ScaffoldFile {
        path: path.to_string(),
        contents,
    }
}

fn readme(name: &str, hint: &str) -> ScaffoldFile {
    file("README.md", format!("# {name}\n\n{hint}\n"))
}

fn rust_cli_files(name: &str) -> Vec<ScaffoldFile> {
    vec![
        file(
            "Cargo.toml",
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
            ),
        ),
        file(
            "src/main.rs",
            format!("fn main() {{\n    println!(\"你好，{name}！\");\n}}\n"),
        ),
        file(".gitignore", "/target\n".to_string()),
        readme(name, "运行：`cargo run`"),
    ]
}

fn rust_lib_files(name: &str) -> Vec<ScaffoldFile> {
    vec![
        file(
            "Cargo.toml",
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
            ),
        ),
        file(
            "src/lib.rs",
            format!(
                "//! {name}\n\n/// 生成一句问候。\npub fn greet(name: &str) -> String {{\n    format!(\"你好，{{name}}！\")\n}}\n\n#[cfg(test)]\nmod tests {{\n    use super::*;\n\n    #[test]\n    fn greet_works() {{\n        assert_eq!(greet(\"世界\"), \"你好，世界！\");\n    }}\n}}\n"
            ),
        ),
        file(".gitignore", "/target\n".to_string()),
        readme(name, "运行测试：`cargo test`"),
    ]
}

fn node_ts_files(name: &str) -> Vec<ScaffoldFile> {
    let package = serde_json::json!({
        "name": name,
        "version": "0.1.0",
        "private": true,
        "description": name,
        "scripts": {
            "build": "tsc -p .",
            "start": "node dist/index.js",
            "dev": "npm run build && npm run start"
        },
        "devDependencies": {
            "typescript": "^5.6.0"
        }
    });
    let tsconfig = serde_json::json!({
        "compilerOptions": {
            "target": "ES2022",
            "module": "commonjs",
            "moduleResolution": "node",
            "outDir": "dist",
            "rootDir": "src",
            "strict": true,
            "esModuleInterop": true,
            "skipLibCheck": true
        },
        "include": ["src"]
    });
    vec![
        file(
            "package.json",
            serde_json::to_string_pretty(&package).unwrap_or_default() + "\n",
        ),
        file(
            "tsconfig.json",
            serde_json::to_string_pretty(&tsconfig).unwrap_or_default() + "\n",
        ),
        file(
            "src/index.ts",
            "function greet(name: string): string {\n  return `你好，${name}！`;\n}\n\nconsole.log(greet(\"世界\"));\n"
                .to_string(),
        ),
        file(".gitignore", "node_modules/\ndist/\n".to_string()),
        readme(name, "安装并运行：`npm install && npm run dev`"),
    ]
}

fn python_files(name: &str) -> Vec<ScaffoldFile> {
    let module = python_module_name(name);
    vec![
        file(
            "pyproject.toml",
            format!(
                "[build-system]\nrequires = [\"setuptools>=68\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"{name}\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n\n[tool.setuptools.packages.find]\nwhere = [\"src\"]\n"
            ),
        ),
        file(
            format!("src/{module}/__init__.py").as_str(),
            format!("\"\"\"{name}\"\"\"\n"),
        ),
        file(
            format!("src/{module}/main.py").as_str(),
            "def main() -> None:\n    print(\"你好，世界！\")\n\n\nif __name__ == \"__main__\":\n    main()\n"
                .to_string(),
        ),
        file(
            ".gitignore",
            "__pycache__/\n*.pyc\n.venv/\ndist/\n*.egg-info/\n".to_string(),
        ),
        readme(name, &format!("运行：`python -m {module}.main`")),
    ]
}

/// Python 包名：小写、`-` 换成 `_`。
pub fn python_module_name(name: &str) -> String {
    name.to_lowercase().replace('-', "_")
}

fn run_hint(template: TemplateKind) -> Vec<String> {
    match template {
        TemplateKind::RustCli => vec!["cargo run".to_string()],
        TemplateKind::RustLib => vec!["cargo test".to_string()],
        TemplateKind::NodeTs => vec![
            "npm install".to_string(),
            "npm run build".to_string(),
            "npm start".to_string(),
        ],
        TemplateKind::Python => vec![
            "python -m venv .venv".to_string(),
            "python -m pip install -e .".to_string(),
        ],
    }
}

fn initialize_git(project_dir: &Path) -> Result<(), String> {
    run_git(project_dir, &["init", "-q", "--initial-branch=main"])
        .or_else(|_| run_git(project_dir, &["init", "-q"]))?;
    run_git(project_dir, &["add", "-A"])?;
    run_git(
        project_dir,
        &[
            "-c",
            "user.name=melody.agents",
            "-c",
            "user.email=agents@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "chore: 初始化项目骨架",
        ],
    )?;
    Ok(())
}

fn run_git(project_dir: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(project_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| format!("未找到 git 命令（{error}），已跳过仓库初始化"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(format!(
        "`git {}` 失败：{}",
        args.join(" "),
        if stderr.is_empty() {
            "无错误输出".to_string()
        } else {
            stderr
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn read(project: &Path, relative: &str) -> Result<String, Box<dyn std::error::Error>> {
        Ok(std::fs::read_to_string(project.join(relative))?)
    }

    #[test]
    fn rust_cli_scaffold_writes_runnable_skeleton() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let options = BootOptions::new(temp.path(), "demo-app", TemplateKind::RustCli);
        let planner = BootScaffolder::new();
        let plan = planner.plan(&options)?;
        assert_eq!(plan.project_dir, temp.path().join("demo-app"));
        assert_eq!(plan.files.len(), 4);
        assert_eq!(plan.commands, vec!["cargo run".to_string()]);

        let result = planner.scaffold(&options)?;
        assert_eq!(result.files_written, 4);
        assert!(!result.git_initialized);
        let cargo = read(&result.project_dir, "Cargo.toml")?;
        assert!(cargo.contains("name = \"demo-app\""));
        assert!(cargo.contains("[dependencies]"));
        let main = read(&result.project_dir, "src/main.rs")?;
        assert!(main.contains("fn main()"));
        assert!(main.contains("你好，demo-app！"));
        assert!(read(&result.project_dir, ".gitignore")?.contains("/target"));
        assert!(read(&result.project_dir, "README.md")?.contains("cargo run"));
        Ok(())
    }

    #[test]
    fn rust_lib_scaffold_contains_a_passing_unit_test() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let options = BootOptions::new(temp.path(), "demo-lib", TemplateKind::RustLib);
        let result = BootScaffolder::new().scaffold(&options)?;
        let lib = read(&result.project_dir, "src/lib.rs")?;
        assert!(lib.contains("pub fn greet"));
        assert!(lib.contains("#[cfg(test)]"));
        assert!(lib.contains("assert_eq!(greet(\"世界\"), \"你好，世界！\")"));
        Ok(())
    }

    #[test]
    fn node_ts_scaffold_writes_valid_json_and_sources() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let options = BootOptions::new(temp.path(), "demo-web", TemplateKind::NodeTs);
        let result = BootScaffolder::new().scaffold(&options)?;
        let package: serde_json::Value =
            serde_json::from_str(&read(&result.project_dir, "package.json")?)?;
        assert_eq!(package["name"], "demo-web");
        assert_eq!(package["scripts"]["build"], "tsc -p .");
        let tsconfig: serde_json::Value =
            serde_json::from_str(&read(&result.project_dir, "tsconfig.json")?)?;
        assert_eq!(tsconfig["compilerOptions"]["outDir"], "dist");
        let source = read(&result.project_dir, "src/index.ts")?;
        assert!(source.contains("function greet"));
        assert!(source.contains("console.log"));
        Ok(())
    }

    #[test]
    fn python_scaffold_normalizes_module_name() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let options = BootOptions::new(temp.path(), "demo-tool", TemplateKind::Python);
        let result = BootScaffolder::new().scaffold(&options)?;
        assert!(result.project_dir.join("src/demo_tool/main.py").is_file());
        assert!(result
            .project_dir
            .join("src/demo_tool/__init__.py")
            .is_file());
        let main = read(&result.project_dir, "src/demo_tool/main.py")?;
        assert!(main.contains("def main()"));
        assert!(main.contains("你好，世界！"));
        let pyproject = read(&result.project_dir, "pyproject.toml")?;
        assert!(pyproject.contains("name = \"demo-tool\""));
        Ok(())
    }

    #[test]
    fn non_empty_directory_is_rejected_unless_forced() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let target = temp.path().join("occupied");
        std::fs::create_dir_all(&target)?;
        std::fs::write(target.join("keep.txt"), "已有内容")?;

        let options = BootOptions::new(temp.path(), "occupied", TemplateKind::RustCli);
        let planner = BootScaffolder::new();
        let error = planner
            .scaffold(&options)
            .err()
            .ok_or("非空目录必须被拒绝")?;
        assert!(error.to_string().contains("非空"), "实际：{error}");
        assert_eq!(
            std::fs::read_to_string(target.join("keep.txt"))?,
            "已有内容"
        );

        let forced = options.clone().with_force(true);
        let result = planner.scaffold(&forced)?;
        assert_eq!(result.files_written, 4);
        assert!(result.project_dir.join("Cargo.toml").is_file());
        assert!(target.join("keep.txt").is_file(), "force 不能删既有文件");
        Ok(())
    }

    #[test]
    fn invalid_names_and_missing_parent_are_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        for name in ["", "1bad", "bad name", "bad/name", "名字"] {
            let options = BootOptions::new(temp.path(), name, TemplateKind::RustCli);
            assert!(
                BootScaffolder::new().plan(&options).is_err(),
                "`{name}` 必须被拒绝"
            );
        }
        let options = BootOptions::new(temp.path().join("missing"), "ok", TemplateKind::RustCli);
        let error = BootScaffolder::new()
            .plan(&options)
            .err()
            .ok_or("父目录不存在必须报错")?;
        assert!(error.to_string().contains("不是目录"));
        Ok(())
    }

    #[test]
    fn git_initialization_is_optional_and_best_effort() -> Result<(), Box<dyn std::error::Error>> {
        let has_git = std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !has_git {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let options =
            BootOptions::new(temp.path(), "git-demo", TemplateKind::RustCli).with_git(true);
        let result = BootScaffolder::new().scaffold(&options)?;
        assert!(result.git_initialized, "git 可用时必须初始化成功");
        assert!(result.project_dir.join(".git").is_dir());
        assert!(result.warnings.is_empty());

        let log = std::process::Command::new("git")
            .args(["log", "--oneline"])
            .current_dir(&result.project_dir)
            .output()?;
        assert!(log.status.success());
        let text = String::from_utf8_lossy(&log.stdout);
        assert!(text.contains("初始化项目骨架"), "实际提交：{text}");
        Ok(())
    }
}
