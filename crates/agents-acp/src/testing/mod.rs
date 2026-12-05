//! 测试脚手架：内存双工 + 可脚本化 Mock ACP Agent。
//!
//! 只在 `cfg(test)` 或 `feature = "testing"` 下编译；生产代码不引用。
//! 集成测试通过 dev-dependency 打开 `testing` feature 使用本模块。

mod mock_agent;

pub use mock_agent::{MockBehavior, MockRequest, MockSession, MockToolCall};
