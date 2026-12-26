// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared Xbox Series console profile selection.
//!
//! `XENORA_CONSOLE` selects either profile for every console-specific
//! service at once. An unset or unknown value keeps the Series X default.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConsoleProfile {
    SeriesS,
    SeriesX,
}

/// Series X physical-memory reservation aperture (99,776 64 KiB pages).
pub(crate) const SERIES_X_RESERVATION_SIZE: u64 = 0x185c_00000;
/// Series S physical-memory reservation aperture (63,632 64 KiB pages).
pub(crate) const SERIES_S_RESERVATION_SIZE: u64 = 0xf890_0000;
const PAGE_BYTES: u64 = 65536;

impl ConsoleProfile {
    pub(crate) fn from_env() -> Self {
        match std::env::var_os("XENORA_CONSOLE") {
            Some(value) if value == "series-s" => Self::SeriesS,
            Some(value) if value == "series-x" => Self::SeriesX,
            _ => Self::SeriesX,
        }
    }

    pub(crate) fn is_series_s(self) -> bool {
        matches!(self, Self::SeriesS)
    }

    /// Guest `ConsoleMode` registry value: Series S `0x60`, Series X `0x64`.
    pub(crate) fn console_mode(self) -> u32 {
        match self {
            Self::SeriesS => 0x60,
            Self::SeriesX => 0x64,
        }
    }

    /// Guest-visible XMem budgets `(GPU-optimal, standard)` in bytes.
    pub(crate) fn title_memory_budgets(self) -> (u64, u64) {
        match self {
            Self::SeriesS => (0, 7_776 << 20),
            Self::SeriesX => (10 * (1 << 30), 7 * (1 << 30) / 2),
        }
    }

    /// DXGI adapter dedicated VRAM in bytes (GPU-optimal budget).
    pub(crate) fn dedicated_vram_bytes(self) -> u64 {
        self.title_memory_budgets().0
    }

    /// DXGI adapter shared system memory in bytes (standard budget).
    pub(crate) fn shared_system_bytes(self) -> u64 {
        self.title_memory_budgets().1
    }

    /// Exact aperture accepted by the physical reservation path.
    pub(crate) fn reservation_size(self) -> u64 {
        match self {
            Self::SeriesS => SERIES_S_RESERVATION_SIZE,
            Self::SeriesX => SERIES_X_RESERVATION_SIZE,
        }
    }

    pub(crate) fn reservation_pages(self) -> u64 {
        self.reservation_size() / PAGE_BYTES
    }

    /// Console name reported in system analytics records.
    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::SeriesS => "Xbox Series S",
            Self::SeriesX => "Xbox Series X",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_console_profiles_have_distinct_console_values() {
        let s = ConsoleProfile::SeriesS;
        let x = ConsoleProfile::SeriesX;
        assert!(s.is_series_s());
        assert!(!x.is_series_s());
        assert_eq!(s.console_mode(), 0x60);
        assert_eq!(x.console_mode(), 0x64);
        assert_eq!(s.display_name(), "Xbox Series S");
        assert_eq!(x.display_name(), "Xbox Series X");
    }

    #[test]
    fn both_console_profiles_have_their_own_memory_and_reservation_shapes() {
        let s = ConsoleProfile::SeriesS;
        let x = ConsoleProfile::SeriesX;
        assert_eq!(s.title_memory_budgets(), (0, 7_776 << 20));
        assert_eq!(s.dedicated_vram_bytes(), 0);
        assert_eq!(s.shared_system_bytes(), 7_776 << 20);
        assert_eq!(x.title_memory_budgets(), (10 << 30, 7 << 29));
        assert_eq!(x.dedicated_vram_bytes(), 10 << 30);
        assert_eq!(x.shared_system_bytes(), 7 << 29);

        assert_eq!(s.reservation_size(), SERIES_S_RESERVATION_SIZE);
        assert_eq!(s.reservation_pages(), 63_632);
        assert_eq!(x.reservation_size(), SERIES_X_RESERVATION_SIZE);
        assert_eq!(x.reservation_pages(), 99_776);
        assert_eq!(s.reservation_size(), 63_632 * PAGE_BYTES);
        assert_eq!(x.reservation_size(), 99_776 * PAGE_BYTES);
    }
}
