//! Settings → Menu bar & mini mode.

use chrono::{DateTime, TimeZone};
use haul_ipc::Until;
use haul_types::Rate;
use haul_ui_markup::tray::MiniPrefs;
use serde::{Deserialize, Serialize};

use crate::i18n::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconStyle {
    /// A tiny live lane map.
    Lanes,
    Speed,
    #[default]
    LanesAndSpeed,
    /// The plain Haul glyph.
    IconOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListCount {
    #[default]
    Three,
    Five,
    AllActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickAction {
    #[default]
    Popover,
    MainWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Floating {
    #[default]
    Off,
    Strip,
    Pill,
}

/// In the order the popover and settings list them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseUntil {
    OneHour,
    Tonight,
    TomorrowMorning,
    TrustedWifi,
    AcPower,
    NextRestart,
}

impl PauseUntil {
    pub const ALL: [Self; 6] = [
        Self::OneHour,
        Self::Tonight,
        Self::TomorrowMorning,
        Self::TrustedWifi,
        Self::AcPower,
        Self::NextRestart,
    ];

    /// In the shown language, as the popover's chip says it.
    pub fn label(self) -> String {
        match self {
            Self::OneHour => tr!("1 hour"),
            Self::Tonight => tr!("Tonight 23:00"),
            Self::TomorrowMorning => tr!("Tomorrow 08:00"),
            Self::TrustedWifi => tr!("On trusted Wi-Fi"),
            Self::AcPower => tr!("On AC power"),
            Self::NextRestart => tr!("Next restart"),
        }
    }

    /// What the host is told, with times resolved against `now`.
    pub(crate) fn resolve<Tz: TimeZone>(self, now: &DateTime<Tz>) -> Option<Until> {
        Some(match self {
            Self::OneHour => Until::Time(crate::clock::unix(now) + 3600),
            Self::Tonight => Until::Time(crate::clock::next(now, 23, 0)?),
            Self::TomorrowMorning => Until::Time(crate::clock::next(now, 8, 0)?),
            Self::TrustedWifi => Until::Unmetered,
            Self::AcPower => Until::AcPower,
            Self::NextRestart => Until::Restart,
        })
    }

    pub(crate) fn index(self) -> usize {
        Self::ALL.iter().position(|&u| u == self).unwrap_or_default()
    }
}

/// The popover's four speed-limit presets, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitPreset {
    Off,
    /// Half the measured link capacity.
    HalfLink,
    Fixed(Rate),
}

impl LimitPreset {
    pub const ALL: [Self; 4] =
        [Self::Off, Self::HalfLink, Self::Fixed(Rate(10_000_000)), Self::Fixed(Rate(2_000_000))];
}

/// What the tray icon, popover and floating windows show.
#[expect(clippy::struct_excessive_bools, reason = "one switch per setting")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MiniModeSettings {
    pub icon: IconStyle,
    /// Lane colours in the icon instead of monochrome.
    pub lane_colours: bool,
    pub count: ListCount,
    pub click: ClickAction,
    pub floating: Floating,
    pub show_total: bool,
    pub show_until: bool,
    pub show_finish: bool,
    pub show_limit: bool,
    pub show_sleep: bool,
    /// Offered in the popover, in `PauseUntil::ALL` order.
    pub until: Vec<PauseUntil>,
}

impl Default for MiniModeSettings {
    fn default() -> Self {
        Self {
            icon: IconStyle::default(),
            lane_colours: false,
            count: ListCount::default(),
            click: ClickAction::default(),
            floating: Floating::default(),
            show_total: true,
            show_until: true,
            show_finish: false,
            show_limit: false,
            show_sleep: true,
            until: PauseUntil::ALL[..4].to_vec(),
        }
    }
}

impl MiniModeSettings {
    /// How many downloads the popover lists.
    pub fn listed(&self) -> usize {
        match self.count {
            ListCount::Three => 3,
            ListCount::Five => 5,
            ListCount::AllActive => usize::MAX,
        }
    }

    pub(super) fn to_prefs(&self) -> MiniPrefs {
        let mask = self.until.iter().fold(0, |m, u| m | (1 << u.index()));
        MiniPrefs {
            icon: index_of(
                &[IconStyle::Lanes, IconStyle::Speed, IconStyle::LanesAndSpeed, IconStyle::IconOnly],
                &self.icon,
            ),
            lane_colours: self.lane_colours,
            count: index_of(&[ListCount::Three, ListCount::Five, ListCount::AllActive], &self.count),
            click: index_of(&[ClickAction::Popover, ClickAction::MainWindow], &self.click),
            floating: index_of(&[Floating::Off, Floating::Strip, Floating::Pill], &self.floating),
            show_total: self.show_total,
            show_until: self.show_until,
            show_finish: self.show_finish,
            show_limit: self.show_limit,
            show_sleep: self.show_sleep,
            until_mask: mask,
        }
    }

    pub(super) fn from_prefs(p: &MiniPrefs) -> Self {
        Self {
            icon: pick(
                &[IconStyle::Lanes, IconStyle::Speed, IconStyle::LanesAndSpeed, IconStyle::IconOnly],
                p.icon,
            ),
            lane_colours: p.lane_colours,
            count: pick(&[ListCount::Three, ListCount::Five, ListCount::AllActive], p.count),
            click: pick(&[ClickAction::Popover, ClickAction::MainWindow], p.click),
            floating: pick(&[Floating::Off, Floating::Strip, Floating::Pill], p.floating),
            show_total: p.show_total,
            show_until: p.show_until,
            show_finish: p.show_finish,
            show_limit: p.show_limit,
            show_sleep: p.show_sleep,
            until: PauseUntil::ALL.into_iter().filter(|u| p.until_mask & (1 << u.index()) != 0).collect(),
        }
    }
}

fn index_of<T: PartialEq>(options: &[T], value: &T) -> i32 {
    options.iter().position(|o| o == value).and_then(|i| i32::try_from(i).ok()).unwrap_or_default()
}

fn pick<T: Copy + Default>(options: &[T], index: i32) -> T {
    usize::try_from(index).ok().and_then(|i| options.get(i).copied()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip() {
        let mut s = MiniModeSettings::default();
        assert_eq!(MiniModeSettings::from_prefs(&s.to_prefs()), s);
        s.icon = IconStyle::IconOnly;
        s.floating = Floating::Pill;
        s.until = vec![PauseUntil::Tonight, PauseUntil::NextRestart];
        let p = s.to_prefs();
        assert_eq!(p.until_mask, 0b10_0010);
        assert_eq!(MiniModeSettings::from_prefs(&p), s);
    }

    #[test]
    fn defaults_match_the_mock() {
        let s = MiniModeSettings::default();
        assert_eq!(s.icon, IconStyle::LanesAndSpeed);
        assert_eq!(s.listed(), 3);
        assert_eq!(s.until.len(), 4);
        assert!(s.show_sleep && !s.show_limit);
    }
}
