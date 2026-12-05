//! `melody-agents-cli` 入口：只负责把进程参数交给库目标，全部逻辑在 `agents_cli`。

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::ExitCode::from(agents_cli::run(&args))
}
