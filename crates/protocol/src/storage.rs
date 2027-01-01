//! What takes the space on the disk of the Mac, and what of it can be built or downloaded again.

use serde::{Deserialize, Serialize};

/// Free space below this share of the disk counts as low.
pub const LOW_SPACE_PERCENT: u64 = 10;
/// And so does less than this. Storage is sold in thousands.
pub const LOW_SPACE_BYTES: u64 = 15_000_000_000;
/// So much more has to be free again before a later shortage is news: these points of the
/// disk, and this many bytes.
pub const LOW_SPACE_MARGIN_PERCENT: u64 = 2;
pub const LOW_SPACE_MARGIN_BYTES: u64 = 5_000_000_000;
/// A measurement that is younger than this is not repeated by a page on its own.
pub const STORAGE_FRESH_MS: u64 = 6 * 3_600_000;
/// The most items that `POST /api/storage/clear` takes at once.
pub const MAX_CLEARED_AT_ONCE: usize = 1_000;

/// Whether this little free space is worth a warning.
pub fn is_low_space(free: u64, total: u64) -> bool {
    free < LOW_SPACE_BYTES
        || u128::from(free) * 100 < u128::from(total) * u128::from(LOW_SPACE_PERCENT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    /// A target folder of cargo.
    Rust,
    /// `.next` of Next.js.
    Next,
    /// `.turbo` of Turborepo.
    Turbo,
    Npm,
    Yarn,
    Pnpm,
    Pip,
    Uv,
    Homebrew,
}

impl StorageKind {
    /// Built from a project, and not downloaded.
    pub fn is_build(self) -> bool {
        matches!(self, Self::Rust | Self::Next | Self::Turbo)
    }

    /// What made it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Next => "Next.js",
            Self::Turbo => "Turborepo",
            Self::Npm => "npm",
            Self::Yarn => "Yarn",
            Self::Pnpm => "pnpm",
            Self::Pip => "pip",
            Self::Uv => "uv",
            Self::Homebrew => "Homebrew",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageItem {
    /// Of the last measurement. Only such an id can be cleared.
    pub id: String,
    pub kind: StorageKind,
    /// The path, with `~` for the home folder.
    pub label: String,
    /// What clearing it frees. `None` if the measurement did not get to it.
    pub size: Option<u64>,
    /// When a file in it was last written.
    pub changed_ms: Option<u64>,
    /// Why it cannot be cleared now, if so.
    pub in_use: Option<String>,
}

/// `GET /api/storage`, and the answer to `POST /api/storage/measure`, which starts a
/// measurement unless one runs. [`DashboardEvent::StorageChanged`](crate::DashboardEvent) says
/// when to ask again.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Of the disk with the home folder. `None` if it cannot be found out.
    pub free: Option<u64>,
    pub total: Option<u64>,
    /// See [`is_low_space`].
    pub low: bool,
    /// When the items were measured. `None` before the first time since the daemon started.
    pub measured_ms: Option<u64>,
    /// How long ago that was, by the clock of the daemon.
    pub age_ms: Option<u64>,
    pub measuring: bool,
    pub clearing: bool,
    /// Why the last measurement is not complete.
    pub problem: Option<String>,
    /// Largest first.
    pub build: Vec<StorageItem>,
    pub caches: Vec<StorageItem>,
}

/// Body of `POST /api/storage/clear`. Nothing but ids of the last measurement can be named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearStorage {
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotCleared {
    pub id: String,
    /// `None` for an id that is not on the list.
    pub label: Option<String>,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Cleared {
    /// What the deleted files took.
    pub freed: u64,
    /// The ids of what is gone.
    pub cleared: Vec<String>,
    pub refused: Vec<NotCleared>,
    /// As it is now.
    pub status: StorageStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_space_is_a_share_or_an_amount() {
        let gb = 1_000_000_000;
        // A large disk: ten percent is more than the amount.
        assert!(is_low_space(99 * gb, 1_000 * gb));
        assert!(!is_low_space(100 * gb, 1_000 * gb));
        // A small one: the amount is more than ten percent.
        assert!(is_low_space(14 * gb, 100 * gb));
        assert!(!is_low_space(15 * gb, 100 * gb));
        assert!(is_low_space(0, 0));
        assert!(!is_low_space(u64::MAX, u64::MAX));
    }

    #[test]
    fn kinds_are_in_two_groups() {
        assert!(StorageKind::Rust.is_build() && StorageKind::Turbo.is_build());
        assert!(!StorageKind::Npm.is_build() && !StorageKind::Homebrew.is_build());
        assert_eq!(
            serde_json::to_string(&StorageKind::Next).unwrap(),
            "\"next\""
        );
    }
}
