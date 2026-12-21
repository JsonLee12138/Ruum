//! Application UI and message localization (`En`, `Zh`, `Ja`, `Ko`).

pub(crate) use ruum_core::i18n::Locale;

/// All supported UI locales in canonical order.
#[cfg(test)]
pub(crate) const ALL_LOCALES: [Locale; 4] =
    [Locale::En, Locale::Zh, Locale::Ja, Locale::Ko];

pub(crate) mod common;
pub(crate) mod explore;
pub(crate) mod messages;
pub(crate) mod pages;
pub(crate) mod review;

/// Pick the localized static string for `locale`.
#[must_use]
pub(crate) const fn pick(
    locale: Locale,
    en: &'static str,
    zh: &'static str,
    ja: &'static str,
    ko: &'static str,
) -> &'static str {
    match locale {
        Locale::En => en,
        Locale::Zh => zh,
        Locale::Ja => ja,
        Locale::Ko => ko,
    }
}

/// Format an item count (`"1 item"` / `"N items"` in English).
#[must_use]
pub(crate) fn item_count(count: usize, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 item".to_owned()
            } else {
                format!("{count} items")
            }
        }
        Locale::Zh => format!("{count} \u{9879}"),
        Locale::Ja => format!("{count} \u{4ef6}"),
        Locale::Ko => format!("{count}\u{ac1c} \u{d56d}\u{baa9}"),
    }
}

/// Format an item count from a `u64`.
#[must_use]
pub(crate) fn item_count_u64(count: u64, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 item".to_owned()
            } else {
                format!("{count} items")
            }
        }
        Locale::Zh => format!("{count} \u{9879}"),
        Locale::Ja => format!("{count} \u{4ef6}"),
        Locale::Ko => format!("{count}\u{ac1c} \u{d56d}\u{baa9}"),
    }
}

/// Format a file count (`"1 file"` / `"N files"` in English).
#[must_use]
pub(crate) fn file_count(count: u64, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 file".to_owned()
            } else {
                format!("{count} files")
            }
        }
        Locale::Zh => format!("{count} \u{4e2a}\u{6587}\u{4ef6}"),
        Locale::Ja => {
            format!("{count} \u{500b}\u{306e}\u{30d5}\u{30a1}\u{30a4}\u{30eb}")
        }
        Locale::Ko => format!("\u{d30c}\u{c77c} {count}\u{ac1c}"),
    }
}

/// Format a directory count (`"1 dir"` / `"N dirs"` in English).
#[must_use]
pub(crate) fn dir_count(count: u64, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 dir".to_owned()
            } else {
                format!("{count} dirs")
            }
        }
        Locale::Zh => format!("{count} \u{4e2a}\u{76ee}\u{5f55}"),
        Locale::Ja => format!(
            "{count} \u{500b}\u{306e}\u{30c7}\u{30a3}\u{30ec}\u{30af}\u{30c8}\u{30ea}"
        ),
        Locale::Ko => {
            format!("\u{b514}\u{b809}\u{d130}\u{b9ac} {count}\u{ac1c}")
        }
    }
}

/// Format an entry count (`"1 entry"` / `"N entries"` in English).
#[must_use]
pub(crate) fn entry_count(count: u64, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 entry".to_owned()
            } else {
                format!("{count} entries")
            }
        }
        Locale::Zh => format!("{count} \u{6761}\u{76ee}"),
        Locale::Ja => format!("{count} \u{4ef6}"),
        Locale::Ko => format!("{count}\u{ac1c} \u{d56d}\u{baa9}"),
    }
}

/// Format a path count (`"1 path"` / `"N paths"` in English).
#[must_use]
pub(crate) fn path_count(count: usize, locale: Locale) -> String {
    match locale {
        Locale::En => {
            if count == 1 {
                "1 path".to_owned()
            } else {
                format!("{count} paths")
            }
        }
        Locale::Zh => format!("{count} \u{4e2a}\u{8def}\u{5f84}"),
        Locale::Ja => format!("{count} \u{4ef6}\u{306e}\u{30d1}\u{30b9}"),
        Locale::Ko => format!("\u{acbd}\u{b85c} {count}\u{ac1c}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plural_helpers_cover_singular_and_plural_across_locales() {
        assert_eq!(item_count(1, Locale::En), "1 item");
        assert_eq!(item_count(3, Locale::En), "3 items");
        assert_eq!(file_count(1, Locale::En), "1 file");
        assert_eq!(file_count(2, Locale::En), "2 files");
        assert_eq!(dir_count(1, Locale::En), "1 dir");
        assert_eq!(dir_count(4, Locale::En), "4 dirs");
        assert_eq!(entry_count(1, Locale::En), "1 entry");
        assert_eq!(entry_count(5, Locale::En), "5 entries");
        assert_eq!(path_count(1, Locale::En), "1 path");
        assert_eq!(path_count(2, Locale::En), "2 paths");

        for locale in [Locale::Zh, Locale::Ja, Locale::Ko] {
            assert!(!item_count(2, locale).is_empty());
            assert!(!item_count_u64(5, locale).is_empty());
            assert!(!file_count(3, locale).is_empty());
            assert!(!dir_count(2, locale).is_empty());
            assert!(!entry_count(9, locale).is_empty());
            assert!(!path_count(4, locale).is_empty());
            assert_ne!(item_count(2, locale), item_count(2, Locale::En));
        }
    }

    #[test]
    fn i18n_dynamic_formatters_truncate_normalize_and_match_help_parity() {
        let expected_help_rows = explore::help::help_rows(Locale::En).len();
        assert!(expected_help_rows > 0);
        for locale in ALL_LOCALES {
            assert_eq!(
                explore::help::help_rows(locale).len(),
                expected_help_rows
            );

            let truncated = messages::ssh_ai_analyze_failed(
                "prod",
                &"x".repeat(220),
                locale,
            );
            assert!(truncated.chars().count() <= 160);
            let timeout =
                messages::ssh_ai_analyze_failed("prod", "timed out", locale);
            let general =
                messages::ssh_ai_analyze_failed("prod", "boom", locale);
            assert_ne!(timeout, general);

            let normal = pages::cloud_fup_label("unknown", locale);
            let high = pages::cloud_fup_label(" yellow ", locale);
            let limit = pages::cloud_fup_label("RED", locale);
            assert_ne!(normal, high);
            assert_ne!(high, limit);
            assert_ne!(normal, limit);
        }
    }

    #[test]
    fn friendly_update_error_localizes_categories_without_raw_codes() {
        let raw_samples = [
            "worker request timed out: Global",
            "SHA-256 mismatch: expected aaa, got bbb",
            "manifest Ed25519 signature verification failed: bad sig",
            "Permission denied (os error 13)",
            "No space left on device (os error 28)",
            "No release package matches this platform",
            "worker returned HTTP 503",
            "worker returned HTTP 404",
            "primary update service unavailable for beta channel (dns error)",
            "failed to extract zip archive",
            "unexpected internal error",
        ];

        for raw in raw_samples {
            let en = pages::friendly_update_error(raw, Locale::En);
            for locale in [Locale::En, Locale::Zh, Locale::Ja, Locale::Ko] {
                let text = pages::friendly_update_error(raw, locale);
                assert!(!text.is_empty());
                assert!(!text.contains("HTTP 503"));
                assert!(!text.contains("HTTP 404"));
                assert!(!text.contains("Ed25519"));
                assert!(!text.contains("SHA-256"));
                assert!(!text.contains("os error"));
                assert!(!text.contains("ureq"));
                if locale != Locale::En {
                    assert_ne!(text, en);
                }
            }
        }
    }
}
