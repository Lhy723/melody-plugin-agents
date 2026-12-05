//! 三套状态词表的显式映射。
//!
//! 仓库里同时存在三套「会话/任务状态」：
//!
//! | 来源 | 取值 |
//! | :--- | :--- |
//! | `agents-db::SessionStatus` | idle / running / waiting_approval / error |
//! | `agents-runtime::board::BoardStatus` | running / waiting_approval / review / done / failed / idle |
//! | `agents-ui::SessionStatus` | idle / running / waiting_approval / error |
//!
//! 它们**语义相近但不相等**（看板多了 review/done/failed）。daemon 是三者唯一的
//! 交汇点，所以把映射集中在这里：每个函数都是穷尽 match，任何一侧新增状态都会
//! 编译失败，而不是在运行期把一个未知字符串塞进 UI。

use agents_runtime::board::BoardStatus;
use agents_ui::SessionStatus as UiSessionStatus;

use agents_db::SessionStatus as DbSessionStatus;

/// 数据库会话状态 → UI 会话状态。
pub fn session_db_to_ui(status: DbSessionStatus) -> UiSessionStatus {
    match status {
        DbSessionStatus::Idle => UiSessionStatus::Idle,
        DbSessionStatus::Running => UiSessionStatus::Running,
        DbSessionStatus::WaitingApproval => UiSessionStatus::WaitingApproval,
        DbSessionStatus::Error => UiSessionStatus::Error,
    }
}

/// UI 会话状态 → 数据库会话状态。
pub fn session_ui_to_db(status: UiSessionStatus) -> DbSessionStatus {
    match status {
        UiSessionStatus::Idle => DbSessionStatus::Idle,
        UiSessionStatus::Running => DbSessionStatus::Running,
        UiSessionStatus::WaitingApproval => DbSessionStatus::WaitingApproval,
        UiSessionStatus::Error => DbSessionStatus::Error,
    }
}

/// 数据库会话状态 → 看板状态。
pub fn session_to_board(status: DbSessionStatus) -> BoardStatus {
    match status {
        DbSessionStatus::Idle => BoardStatus::Idle,
        DbSessionStatus::Running => BoardStatus::Running,
        DbSessionStatus::WaitingApproval => BoardStatus::WaitingApproval,
        DbSessionStatus::Error => BoardStatus::Failed,
    }
}

/// 看板状态 → UI 会话状态。
///
/// UI 的会话角标只有四态，因此 `Review` / `Done` 折叠成 `Idle`（它们都不是
/// 「正在跑」），`Failed` 映射成 `Error`。真正的六态信息保留在待办列表里。
pub fn board_to_ui(status: BoardStatus) -> UiSessionStatus {
    match status {
        BoardStatus::Idle | BoardStatus::Review | BoardStatus::Done => UiSessionStatus::Idle,
        BoardStatus::Running => UiSessionStatus::Running,
        BoardStatus::WaitingApproval => UiSessionStatus::WaitingApproval,
        BoardStatus::Failed => UiSessionStatus::Error,
    }
}

/// 看板卡片用：会话状态先升到看板六态，再落到 UI 四态。
pub fn session_board_ui(status: DbSessionStatus) -> UiSessionStatus {
    board_to_ui(session_to_board(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_session_states_round_trip_through_ui() {
        for status in DbSessionStatus::ALL {
            assert_eq!(
                session_ui_to_db(session_db_to_ui(status)),
                status,
                "{status}"
            );
        }
    }

    #[test]
    fn board_states_collapse_without_losing_activity() {
        assert_eq!(board_to_ui(BoardStatus::Running), UiSessionStatus::Running);
        assert_eq!(
            board_to_ui(BoardStatus::WaitingApproval),
            UiSessionStatus::WaitingApproval
        );
        assert_eq!(board_to_ui(BoardStatus::Failed), UiSessionStatus::Error);
        for idle_like in [BoardStatus::Idle, BoardStatus::Review, BoardStatus::Done] {
            assert_eq!(board_to_ui(idle_like), UiSessionStatus::Idle);
        }
    }

    #[test]
    fn failed_sessions_are_not_reported_as_idle() {
        assert_eq!(
            session_board_ui(DbSessionStatus::Error),
            UiSessionStatus::Error
        );
        assert_eq!(
            session_board_ui(DbSessionStatus::WaitingApproval),
            UiSessionStatus::WaitingApproval
        );
    }
}
