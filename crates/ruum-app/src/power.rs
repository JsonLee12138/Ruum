//! Fixed worker presets and CPU budget calculation.

use crate::i18n::{Locale, common};
use ruum_core::scan_threads::ScanThreads;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PowerEfficiency {
    Miser,
    #[default]
    Balanced,
    Aggressive,
    DrainMyBattery,
}

impl PowerEfficiency {
    pub(crate) const ALL: [Self; 4] = [
        Self::Miser,
        Self::Balanced,
        Self::Aggressive,
        Self::DrainMyBattery,
    ];

    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::Miser => "miser",
            Self::Balanced => "balanced",
            Self::Aggressive => "aggressive",
            Self::DrainMyBattery => "drain-my-battery",
        }
    }

    #[must_use]
    pub(crate) const fn name_in(self, locale: Locale) -> &'static str {
        common::power_name(self, locale)
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|preset| preset.key() == value.trim())
    }

    pub(crate) fn threads(self, cpus: usize) -> usize {
        let cpus = cpus.max(1);
        match self {
            Self::Miser => 2.min(cpus),
            Self::Balanced => 4.min(cpus),
            Self::Aggressive => 8.min(cpus),
            Self::DrainMyBattery => cpus,
        }
    }

    #[must_use]
    pub(crate) fn label_in(self, cpus: usize, locale: Locale) -> String {
        common::power_label(
            self.name_in(locale),
            &workers_in(self.threads(cpus), locale),
            locale,
        )
    }

    /// A preset that would run no more workers than the one below it, on a
    /// machine with this many CPUs, is a duplicate there and is not offered.
    pub(crate) fn available(self, cpus: usize) -> bool {
        // Declared in `ALL` order, so the discriminant is the index.
        let index = self as usize;
        index
            .checked_sub(1)
            .and_then(|prev| Self::ALL.get(prev))
            .is_none_or(|below| self.threads(cpus) > below.threads(cpus))
    }

    /// How many of the four gauge bars `threads` workers fill: the presets
    /// offered here that run no more than that, so a custom count reads on
    /// the same scale.
    pub(crate) fn signal(threads: usize, cpus: usize) -> usize {
        Self::ALL
            .into_iter()
            .filter(|preset| {
                preset.available(cpus) && preset.threads(cpus) <= threads
            })
            .count()
            .max(1)
    }

    pub(crate) fn policy(self, cpus: usize) -> ScanThreads {
        ScanThreads {
            max_threads: self.threads(cpus),
            adaptive: false,
            system_cpu_limit: None,
            ..ScanThreads::default()
        }
    }
}

#[must_use]
pub(crate) fn workers_in(count: usize, locale: Locale) -> String {
    common::workers(count, locale)
}

pub(crate) fn cpu_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_fixed_and_show_the_effective_cpu_limit() {
        for (preset, expected) in
            PowerEfficiency::ALL.into_iter().zip([2, 4, 8, 18])
        {
            let policy = preset.policy(18);
            assert_eq!(policy.max_threads, expected);
            assert!(!policy.adaptive);
            assert_eq!(policy.system_cpu_limit, None);
            assert_eq!(preset.threads(1), 1);
            assert_eq!(PowerEfficiency::parse(preset.key()), Some(preset));
        }
        assert_eq!(
            PowerEfficiency::parse("balanced\n"),
            Some(PowerEfficiency::Balanced)
        );
        assert_eq!(PowerEfficiency::parse("unknown"), None);
        assert_eq!(PowerEfficiency::Balanced.threads(3), 3);
        assert_eq!(
            PowerEfficiency::DrainMyBattery.label_in(18, Locale::En),
            "Drain My Battery (18 workers)"
        );
    }

    #[test]
    fn presets_that_add_no_workers_are_not_offered() {
        use PowerEfficiency as P;
        let offered = |cpus| {
            P::ALL
                .into_iter()
                .filter(|preset| preset.available(cpus))
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(18), P::ALL);
        assert_eq!(offered(10), P::ALL);
        assert_eq!(offered(8), [P::Miser, P::Balanced, P::Aggressive]);
        assert_eq!(offered(6), [P::Miser, P::Balanced, P::Aggressive]);
        assert_eq!(offered(4), [P::Miser, P::Balanced]);
        assert_eq!(offered(3), [P::Miser, P::Balanced]);
        assert_eq!(offered(2), [P::Miser]);
        assert_eq!(offered(1), [P::Miser]);
        // The gauge counts what is offered, so a small machine running
        // everything it has reads as full as the menu allows.
        assert_eq!(P::signal(4, 18), 2);
        assert_eq!(P::signal(18, 18), 4);
        assert_eq!(P::signal(4, 4), 2);
        assert_eq!(P::signal(1, 18), 1);
        assert_eq!(P::signal(12, 18), 3);
    }
}
