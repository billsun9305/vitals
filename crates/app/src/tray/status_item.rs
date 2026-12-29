//! Everything the menu bar displays, as pure functions over a `Snapshot`.
//!
//! Kept free of AppKit deliberately: a rendered status item cannot be
//! asserted on from `cargo test`, but the strings, levels and state
//! transitions that go into it can. `controller` and `display` are the
//! AppKit side; they render the `DisplayState` computed here and touch
//! nothing when it has not changed.

use vitals_core::schema::{PressureLevel, Snapshot, ThermalState};

/// The menu bar string. Text, not a graph: it is redrawn only when it
/// changes, which is what keeps the idle cost near zero.
pub fn format_title(s: &Snapshot) -> String {
    let gb = s.mem_used_mb as f32 / 1024.0;
    // 99.95, not 100.0: the else branch formats with {:.1}, which rounds up,
    // so anything from 99.95 GB renders as "100.0G" and blows the width
    // budget by a character. Branch on what will be *printed*, not on the
    // value.
    if gb >= 99.95 {
        // Three significant digits are enough, and the decimal would push
        // the item past its width budget on a 128 GB machine.
        format!("{:.0}% · {:.0}G", s.cpu_pct, gb)
    } else {
        format!("{:.0}% · {:.1}G", s.cpu_pct, gb)
    }
}

/// Appended to the title while an update is available: a space, then
/// U+25CF, drawn in the accent colour by the controller.
pub const UPDATE_BADGE: &str = " ●";

/// Shown in the menu bar before the first sample lands.
pub const PLACEHOLDER_TITLE: &str = "…";

/// Shown in the menu bar once the worker is gone for good. Deliberately not
/// a number: stale numbers that never move again are worse than no numbers.
pub const FAILED_TITLE: &str = "⚠";

/// What the status item shows: the digits, and whether the badge follows
/// them. Two states that differ only in the badge are different titles,
/// so a badge appearing or disappearing is redrawn like any other change
/// — and nothing else is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleState {
    pub title: String,
    pub badge: bool,
}

impl TitleState {
    /// The full string, and the badge's range within it as `NSRange`
    /// counts: UTF-16 code units, not bytes or chars.
    pub fn render(&self) -> (String, Option<(usize, usize)>) {
        if !self.badge {
            return (self.title.clone(), None);
        }
        let location = self.title.encode_utf16().count();
        let length = UPDATE_BADGE.encode_utf16().count();
        (
            format!("{}{UPDATE_BADGE}", self.title),
            Some((location, length)),
        )
    }
}

/// How the status item presents itself. Text is the original readout and
/// the default; the icon modes trade the digits for menu bar width on
/// crowded bars (a notch leaves little room), keeping the full numbers in
/// the tooltip, the accessibility value and the dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayMode {
    Text,
    Icon,
    IconCpu,
}

/// The `NSUserDefaults` key the mode persists under. The value is
/// `DisplayMode::as_str`; anything else — absent, or written by a newer
/// build — falls back to Text rather than guessing.
pub const DISPLAY_MODE_KEY: &str = "menuBarDisplayMode";

impl DisplayMode {
    pub const ALL: [DisplayMode; 3] = [DisplayMode::Text, DisplayMode::Icon, DisplayMode::IconCpu];

    pub fn parse(stored: Option<&str>) -> DisplayMode {
        match stored {
            Some("icon") => DisplayMode::Icon,
            Some("iconCpu") => DisplayMode::IconCpu,
            // "text", absent, and anything unrecognised.
            _ => DisplayMode::Text,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DisplayMode::Text => "text",
            DisplayMode::Icon => "icon",
            DisplayMode::IconCpu => "iconCpu",
        }
    }

    /// The dropdown row's label.
    pub fn menu_label(self) -> &'static str {
        match self {
            DisplayMode::Text => "Text",
            DisplayMode::Icon => "Icon",
            DisplayMode::IconCpu => "Icon + CPU",
        }
    }

    /// The `NSMenuItem` tag carrying the mode through the action selector.
    pub fn tag(self) -> isize {
        match self {
            DisplayMode::Text => 0,
            DisplayMode::Icon => 1,
            DisplayMode::IconCpu => 2,
        }
    }

    pub fn from_tag(tag: isize) -> Option<DisplayMode> {
        DisplayMode::ALL.into_iter().find(|mode| mode.tag() == tag)
    }
}

/// Headline value turns orange here and red at `CRIT_PCT`. Shared by the
/// dropdown panel and the icon so the two never disagree about what counts
/// as busy.
pub const WARN_PCT: f32 = 70.0;
pub const CRIT_PCT: f32 = 90.0;

/// How loudly a value should be coloured. Ordered: `max` is the worse of
/// two signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Normal,
    Warn,
    Crit,
}

pub fn level(pct: f32) -> Level {
    if pct >= CRIT_PCT {
        Level::Crit
    } else if pct >= WARN_PCT {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// Memory is judged by the kernel's own pressure signal first — that is
/// what actually makes a Mac feel slow — and by the used fraction only as a
/// fallback for when the signal is unavailable.
pub fn mem_level(used_mb: u64, total_mb: u64, pressure: PressureLevel) -> Level {
    match pressure {
        PressureLevel::Critical => Level::Crit,
        PressureLevel::Warning => Level::Warn,
        PressureLevel::Normal => Level::Normal,
        PressureLevel::Unknown => {
            if total_mb == 0 {
                Level::Normal
            } else {
                level(used_mb as f32 / total_mb as f32 * 100.0)
            }
        }
    }
}

/// The kernel's thermal signal, on the same scale. `Fair` is the machine
/// warm but coping — not worth colouring the menu bar over — and `Unknown`
/// says nothing, so both stay Normal.
pub fn thermal_level(state: ThermalState) -> Level {
    match state {
        ThermalState::Critical => Level::Crit,
        ThermalState::Serious => Level::Warn,
        ThermalState::Nominal | ThermalState::Fair | ThermalState::Unknown => Level::Normal,
    }
}

/// The signals that may colour the icon the moment they change: kernel
/// memory pressure and thermal state. Both are already debounced by the
/// kernel, unlike a CPU percentage, so they need no streak of their own.
/// Deliberately not `pressure::evaluate` — that walks the process table to
/// name suspects, which is dropdown/dashboard work, not a per-tick tray
/// cost.
pub fn signal_level(s: &Snapshot) -> Level {
    mem_level(s.mem_used_mb, s.mem_total_mb, s.mem_pressure).max(thermal_level(s.thermal_state))
}

/// Consecutive samples a CPU level must hold before the icon follows it,
/// in either direction. At the closed-menu cadence that is ~15s on AC
/// power: a compile burst that spikes one sample never recolours the menu
/// bar, and a machine that stays saturated still says so.
pub const DEBOUNCE_SAMPLES: u8 = 3;

/// The CPU contribution to the icon level, debounced. Raw CPU crosses 70%
/// constantly on a working machine; an icon that flickers orange on every
/// burst teaches the user to ignore it, which is worse than no icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuDebounce {
    level: Level,
    up_streak: u8,
    down_streak: u8,
}

impl Default for CpuDebounce {
    fn default() -> Self {
        CpuDebounce {
            level: Level::Normal,
            up_streak: 0,
            down_streak: 0,
        }
    }
}

impl CpuDebounce {
    pub fn new() -> CpuDebounce {
        CpuDebounce::default()
    }

    pub fn level(&self) -> Level {
        self.level
    }

    /// Fold one sample in and return the level the icon should use. A
    /// sample above the current level builds the up streak (and clears the
    /// down streak), below builds the down streak, and level with it
    /// clears both. The streak reaching `DEBOUNCE_SAMPLES` moves the level
    /// to that sample's raw level — including a jump straight from Normal
    /// to Crit when the streak was built through Warn.
    pub fn update(&mut self, cpu_pct: f32) -> Level {
        let raw = level(cpu_pct);
        if raw > self.level {
            self.up_streak = self.up_streak.saturating_add(1);
            self.down_streak = 0;
            if self.up_streak >= DEBOUNCE_SAMPLES {
                self.level = raw;
                self.up_streak = 0;
            }
        } else if raw < self.level {
            self.down_streak = self.down_streak.saturating_add(1);
            self.up_streak = 0;
            if self.down_streak >= DEBOUNCE_SAMPLES {
                self.level = raw;
                self.down_streak = 0;
            }
        } else {
            self.up_streak = 0;
            self.down_streak = 0;
        }
        self.level
    }
}

/// What the icon says, before colour and shape are chosen for it. `Pending`
/// is before the first sample; `Failed` is the sampler gone for good.
/// Colour and shape both encode the state (see `display`), so it survives
/// colour-blindness and a monochrome screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconState {
    Pending,
    Normal,
    Warning,
    Critical,
    Failed,
}

impl From<Level> for IconState {
    fn from(level: Level) -> IconState {
        match level {
            Level::Normal => IconState::Normal,
            Level::Warn => IconState::Warning,
            Level::Crit => IconState::Critical,
        }
    }
}

/// The worse of the debounced CPU level and the immediate kernel signals.
pub fn icon_state(cpu: Level, signal: Level) -> IconState {
    IconState::from(cpu.max(signal))
}

impl IconState {
    /// The SF Symbol for the state. `waveform.path.ecg` has no filled or
    /// exclamation variant, so Warning and Critical step through its
    /// rectangle family instead — plain trace, outlined rectangle, filled
    /// rectangle — which keeps one glyph recognisable at every level while
    /// the shape still changes with the colour. `display` falls back to
    /// the plain trace if a name is ever missing on the running macOS.
    pub fn symbol_name(self) -> &'static str {
        match self {
            IconState::Pending | IconState::Normal => "waveform.path.ecg",
            IconState::Warning => "waveform.path.ecg.rectangle",
            IconState::Critical => "waveform.path.ecg.rectangle.fill",
            IconState::Failed => "exclamationmark.triangle.fill",
        }
    }

    fn word(self) -> &'static str {
        match self {
            IconState::Pending => "Sampling…",
            IconState::Normal => "Normal",
            IconState::Warning => "Warning",
            IconState::Critical => "Critical",
            IconState::Failed => "Sampling failed",
        }
    }
}

/// The full status in words: the icon modes' tooltip and accessibility
/// value, where the digits the icon gave up still live.
pub fn status_text(snapshot: Option<&Snapshot>, state: IconState, badge: bool) -> String {
    let mut text = match (state, snapshot) {
        (IconState::Normal | IconState::Warning | IconState::Critical, Some(s)) => format!(
            "Vitals — CPU {:.0}% · Memory {:.1}/{:.1} GB · {}",
            s.cpu_pct,
            s.mem_used_mb as f32 / 1024.0,
            s.mem_total_mb as f32 / 1024.0,
            state.word(),
        ),
        _ => format!("Vitals — {}", state.word()),
    };
    if badge {
        text.push_str(" · Update available");
    }
    text
}

/// Everything the status item is currently showing, as one comparable
/// value. The controller recomputes it per sample and applies only the
/// fields that moved; an unchanged state costs no AppKit call at all,
/// which is the idle budget rule the text title already followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayState {
    pub mode: DisplayMode,
    pub icon: IconState,
    /// An update is available: the accent dot, after the digits in Text
    /// mode and composited onto the icon's corner in the icon modes.
    pub badge: bool,
    /// The menu bar is dark. Only the icon modes care — the composited
    /// glyph colour is chosen per appearance — so Text forces it false
    /// and an appearance flip never redraws the digits.
    pub dark: bool,
    /// The button title: the full readout in Text mode, just the CPU
    /// percentage in Icon + CPU, empty in Icon (and before the first
    /// sample in Icon + CPU). The badge dot is not part of it; see
    /// `TitleState::render`.
    pub title: String,
    /// Tooltip and accessibility value. `None` in Text mode, where the
    /// digits already say it and VoiceOver reads the title.
    pub tooltip: Option<String>,
}

pub fn display_state(
    mode: DisplayMode,
    icon: IconState,
    badge: bool,
    dark: bool,
    snapshot: Option<&Snapshot>,
) -> DisplayState {
    let title = match mode {
        DisplayMode::Text => {
            if icon == IconState::Failed {
                FAILED_TITLE.to_string()
            } else if let Some(s) = snapshot {
                format_title(s)
            } else {
                PLACEHOLDER_TITLE.to_string()
            }
        }
        DisplayMode::Icon => String::new(),
        DisplayMode::IconCpu => match (icon, snapshot) {
            (IconState::Failed, _) | (_, None) => String::new(),
            (_, Some(s)) => format!("{:.0}%", s.cpu_pct),
        },
    };
    DisplayState {
        mode,
        icon,
        badge,
        dark: dark && mode != DisplayMode::Text,
        title,
        tooltip: (mode != DisplayMode::Text).then(|| status_text(snapshot, icon, badge)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vitals_core::schema::{Host, SCHEMA_VERSION};

    /// A zeroed `Snapshot` with the fields the status item reads set.
    ///
    /// The brief built this through `build_snapshot(SnapshotInputs { .. })`,
    /// which needs `macmon` as a dev-dependency of this crate. The manifest
    /// is off-limits for this task, and a struct literal is in any case the
    /// tighter unit test: it pins the exact inputs the pure functions read
    /// without routing them through another function's rounding.
    fn snap(cpu: f32, mem_used: u64) -> Snapshot {
        Snapshot {
            schema_version: SCHEMA_VERSION,
            sampled_at: "2026-09-07T22:04:05Z".into(),
            sample_ms: 1000,
            host: Host {
                chip: "Apple M3 Pro".into(),
                model: "Mac15,6".into(),
                ecpu_cores: 6,
                pcpu_cores: 6,
                gpu_cores: 18,
                ncpu: 12,
            },
            cpu_pct: cpu,
            cpu_scaled_pct: 0.0,
            ecpu_pct: 0.0,
            ecpu_freq_mhz: 0,
            pcpu_pct: 0.0,
            pcpu_freq_mhz: 0,
            cores: Vec::new(),
            gpu_pct: 0.0,
            gpu_freq_mhz: 0,
            mem_total_mb: 36_864,
            mem_used_mb: mem_used,
            swap_total_mb: 0,
            swap_used_mb: 0,
            mem_pressure: PressureLevel::Normal,
            power_total_w: 0.0,
            power_cpu_w: 0.0,
            power_gpu_w: 0.0,
            power_ane_w: 0.0,
            power_ram_w: 0.0,
            power_sys_w: 0.0,
            temp_cpu_c: 0.0,
            temp_gpu_c: 0.0,
            fans: Vec::new(),
            load_avg: [1.0, 1.0, 1.0],
            uptime_s: 1,
            thermal_state: ThermalState::Nominal,
        }
    }

    #[test]
    fn title_is_short_and_fixed_width() {
        assert_eq!(format_title(&snap(12.4, 18_211)), "12% · 17.8G");
        assert_eq!(format_title(&snap(100.0, 4_096)), "100% · 4.0G");
        assert_eq!(format_title(&snap(0.0, 512)), "0% · 0.5G");
    }

    #[test]
    fn large_memory_drops_the_decimal_to_stay_short() {
        // Menu bar real estate is contested; a long title pushes other items
        // off. A 128 GB Mac Studio is the widest realistic case.
        assert_eq!(format_title(&snap(100.0, 131_072)), "100% · 128G");
    }

    #[test]
    fn title_never_exceeds_twelve_characters() {
        // A handful of hand-picked sizes cannot find a rounding boundary, so
        // sweep instead: every 7 MB from 0 to ~195 GB, at the widest CPU
        // string there is. The prime step keeps the samples from landing
        // only on round GB values, which is exactly where the bug wasn't.
        for mb in (0..=200_000).step_by(7) {
            let t = format_title(&snap(100.0, mb));
            assert!(t.chars().count() <= 12, "title too long at {mb} MB: {t:?}");
        }
    }

    #[test]
    fn the_decimal_is_dropped_before_the_hundred_gigabyte_mark() {
        // 99.95 GB and up print as "100.0G" under {:.1}, one character over
        // budget, so the branch has to fire below 100 GB, not at it.
        assert_eq!(format_title(&snap(100.0, 102_348)), "100% · 99.9G");
        assert_eq!(format_title(&snap(100.0, 102_349)), "100% · 100G");
    }

    #[test]
    fn the_badge_alone_is_a_change() {
        let plain = TitleState {
            title: "12% · 17.8G".into(),
            badge: false,
        };
        let badged = TitleState {
            title: "12% · 17.8G".into(),
            badge: true,
        };
        assert_ne!(plain, badged, "a badge appearing must count as a redraw");
        assert_eq!(
            plain,
            TitleState {
                title: "12% · 17.8G".into(),
                badge: false
            }
        );
    }

    #[test]
    fn a_badged_title_ends_in_the_badge_with_its_utf16_range() {
        let (text, range) = TitleState {
            title: "12% · 17.8G".into(),
            badge: true,
        }
        .render();
        assert_eq!(text, "12% · 17.8G ●");
        // `·` and `●` are one UTF-16 unit each, so the badge starts at 11
        // and is two units long (the space and the dot).
        assert_eq!(range, Some((11, 2)));
        assert_eq!(UPDATE_BADGE.encode_utf16().count(), 2);
    }

    #[test]
    fn an_unbadged_title_renders_bare() {
        let (text, range) = TitleState {
            title: "⚠".into(),
            badge: false,
        }
        .render();
        assert_eq!(text, "⚠");
        assert_eq!(range, None);
    }

    #[test]
    fn stored_modes_parse_and_everything_else_falls_back_to_text() {
        assert_eq!(DisplayMode::parse(Some("text")), DisplayMode::Text);
        assert_eq!(DisplayMode::parse(Some("icon")), DisplayMode::Icon);
        assert_eq!(DisplayMode::parse(Some("iconCpu")), DisplayMode::IconCpu);
        // Absent, and values no build wrote: the default, never a guess.
        assert_eq!(DisplayMode::parse(None), DisplayMode::Text);
        assert_eq!(DisplayMode::parse(Some("")), DisplayMode::Text);
        assert_eq!(DisplayMode::parse(Some("Icon")), DisplayMode::Text);
        assert_eq!(DisplayMode::parse(Some("graph")), DisplayMode::Text);
        for mode in DisplayMode::ALL {
            assert_eq!(DisplayMode::parse(Some(mode.as_str())), mode);
            assert_eq!(DisplayMode::from_tag(mode.tag()), Some(mode));
        }
        assert_eq!(DisplayMode::from_tag(3), None);
        assert_eq!(DisplayMode::from_tag(-1), None);
    }

    #[test]
    fn headline_values_escalate_at_seventy_and_ninety() {
        assert_eq!(level(69.9), Level::Normal);
        assert_eq!(level(70.0), Level::Warn);
        assert_eq!(level(89.9), Level::Warn);
        assert_eq!(level(90.0), Level::Crit);
    }

    #[test]
    fn memory_trusts_the_kernel_pressure_signal_over_the_used_fraction() {
        // 20% used but the kernel says warning: warning wins. This is the
        // case a compressed-memory Mac actually presents.
        assert_eq!(
            mem_level(6_000, 32_768, PressureLevel::Warning),
            Level::Warn
        );
        assert_eq!(
            mem_level(6_000, 32_768, PressureLevel::Critical),
            Level::Crit
        );
        // 95% used but the kernel is fine: fine.
        assert_eq!(
            mem_level(31_000, 32_768, PressureLevel::Normal),
            Level::Normal
        );
        // No signal: fall back to the fraction.
        assert_eq!(
            mem_level(31_000, 32_768, PressureLevel::Unknown),
            Level::Crit
        );
        assert_eq!(mem_level(1, 0, PressureLevel::Unknown), Level::Normal);
    }

    #[test]
    fn thermal_escalates_only_when_the_machine_is_throttling() {
        assert_eq!(thermal_level(ThermalState::Nominal), Level::Normal);
        assert_eq!(thermal_level(ThermalState::Fair), Level::Normal);
        assert_eq!(thermal_level(ThermalState::Unknown), Level::Normal);
        assert_eq!(thermal_level(ThermalState::Serious), Level::Warn);
        assert_eq!(thermal_level(ThermalState::Critical), Level::Crit);
    }

    #[test]
    fn the_signal_level_is_the_worse_kernel_signal() {
        let mut s = snap(10.0, 18_211);
        assert_eq!(signal_level(&s), Level::Normal);
        s.thermal_state = ThermalState::Serious;
        assert_eq!(signal_level(&s), Level::Warn);
        s.mem_pressure = PressureLevel::Critical;
        assert_eq!(signal_level(&s), Level::Crit);
        // CPU is not a signal: it goes through the debounce instead.
        let busy = snap(100.0, 18_211);
        assert_eq!(signal_level(&busy), Level::Normal);
    }

    #[test]
    fn cpu_must_hold_a_level_for_three_samples_before_the_icon_follows() {
        let mut d = CpuDebounce::new();
        assert_eq!(d.update(95.0), Level::Normal);
        assert_eq!(d.update(95.0), Level::Normal);
        assert_eq!(d.update(95.0), Level::Crit);
        // And back down the same way: two quiet samples are not enough.
        assert_eq!(d.update(10.0), Level::Crit);
        assert_eq!(d.update(10.0), Level::Crit);
        assert_eq!(d.update(10.0), Level::Normal);
    }

    #[test]
    fn a_flapping_cpu_never_recolours_the_icon() {
        let mut d = CpuDebounce::new();
        for _ in 0..20 {
            assert_eq!(d.update(71.0), Level::Normal);
            assert_eq!(d.update(69.0), Level::Normal);
        }
        // A sample level with the current state also breaks the streak.
        assert_eq!(d.update(80.0), Level::Normal);
        assert_eq!(d.update(80.0), Level::Normal);
        assert_eq!(d.update(50.0), Level::Normal);
        assert_eq!(d.update(80.0), Level::Normal);
        assert_eq!(d.update(80.0), Level::Normal);
        assert_eq!(d.update(80.0), Level::Warn);
    }

    #[test]
    fn a_streak_built_through_warn_lands_on_crit() {
        let mut d = CpuDebounce::new();
        assert_eq!(d.update(75.0), Level::Normal);
        assert_eq!(d.update(75.0), Level::Normal);
        assert_eq!(d.update(95.0), Level::Crit);
        // Stepping down one level at a time works too.
        assert_eq!(d.update(75.0), Level::Crit);
        assert_eq!(d.update(75.0), Level::Crit);
        assert_eq!(d.update(75.0), Level::Warn);
    }

    #[test]
    fn the_icon_state_is_the_worse_of_cpu_and_signals() {
        assert_eq!(icon_state(Level::Normal, Level::Normal), IconState::Normal);
        assert_eq!(icon_state(Level::Warn, Level::Normal), IconState::Warning);
        assert_eq!(icon_state(Level::Normal, Level::Crit), IconState::Critical);
        assert_eq!(icon_state(Level::Crit, Level::Warn), IconState::Critical);
    }

    #[test]
    fn every_icon_state_has_its_own_symbol_except_pending() {
        // Pending shares Normal's trace and differs by dimming; the rest
        // must differ in shape, not only in colour.
        assert_eq!(
            IconState::Pending.symbol_name(),
            IconState::Normal.symbol_name()
        );
        let names = [
            IconState::Normal.symbol_name(),
            IconState::Warning.symbol_name(),
            IconState::Critical.symbol_name(),
            IconState::Failed.symbol_name(),
        ];
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn status_text_carries_the_digits_the_icon_gave_up() {
        let s = snap(42.4, 18_211);
        assert_eq!(
            status_text(Some(&s), IconState::Normal, false),
            "Vitals — CPU 42% · Memory 17.8/36.0 GB · Normal"
        );
        assert_eq!(
            status_text(Some(&s), IconState::Warning, true),
            "Vitals — CPU 42% · Memory 17.8/36.0 GB · Warning · Update available"
        );
        assert_eq!(
            status_text(None, IconState::Pending, false),
            "Vitals — Sampling…"
        );
        assert_eq!(
            status_text(Some(&s), IconState::Failed, false),
            "Vitals — Sampling failed"
        );
    }

    #[test]
    fn display_state_titles_follow_the_mode() {
        let s = snap(42.4, 18_211);
        let text = display_state(DisplayMode::Text, IconState::Normal, false, true, Some(&s));
        assert_eq!(text.title, "42% · 17.8G");
        assert_eq!(text.tooltip, None);
        // Text ignores appearance: a flip must not redraw the digits.
        assert!(!text.dark);

        let icon = display_state(DisplayMode::Icon, IconState::Normal, false, true, Some(&s));
        assert_eq!(icon.title, "");
        assert!(icon.dark);
        assert_eq!(
            icon.tooltip.as_deref(),
            Some("Vitals — CPU 42% · Memory 17.8/36.0 GB · Normal")
        );

        let icon_cpu = display_state(
            DisplayMode::IconCpu,
            IconState::Warning,
            true,
            false,
            Some(&s),
        );
        assert_eq!(icon_cpu.title, "42%");
        assert!(icon_cpu.badge);
    }

    #[test]
    fn display_state_before_the_first_sample_and_after_a_failure() {
        let pending = display_state(DisplayMode::Text, IconState::Pending, false, false, None);
        assert_eq!(pending.title, PLACEHOLDER_TITLE);
        let pending_cpu =
            display_state(DisplayMode::IconCpu, IconState::Pending, false, false, None);
        assert_eq!(pending_cpu.title, "");
        assert_eq!(pending_cpu.tooltip.as_deref(), Some("Vitals — Sampling…"));

        // A dead sampler replaces even good numbers, in every mode.
        let s = snap(42.4, 18_211);
        let failed = display_state(DisplayMode::Text, IconState::Failed, false, false, Some(&s));
        assert_eq!(failed.title, FAILED_TITLE);
        let failed_cpu = display_state(
            DisplayMode::IconCpu,
            IconState::Failed,
            false,
            false,
            Some(&s),
        );
        assert_eq!(failed_cpu.title, "");
        assert_eq!(
            failed_cpu.tooltip.as_deref(),
            Some("Vitals — Sampling failed")
        );
    }
}
