//! Running removal, completion summary, and navigation history card strings.

use crate::i18n::{Locale, item_count_u64, pick};

pub(crate) const fn removing_title(locale: Locale) -> &'static str {
    pick(
        locale,
        "Removing",
        "\u{6b63}\u{5728}\u{6e05}\u{7406}",
        "\u{524a}\u{9664}\u{4e2d}",
        "\u{c0ad}\u{c81c} \u{c911}",
    )
}

pub(crate) fn removing_subtitle(
    done: u64,
    total: usize,
    locale: Locale,
) -> String {
    match locale {
        Locale::En => format!("{done} of {total} done"),
        Locale::Zh => format!("\u{5df2}\u{5b8c}\u{6210} {done} / {total}"),
        Locale::Ja => {
            format!("{total} \u{4ef6}\u{4e2d} {done} \u{4ef6}\u{5b8c}\u{4e86}")
        }
        Locale::Ko => {
            format!("{total}\u{ac1c} \u{c911} {done}\u{ac1c} \u{c644}\u{b8cc}")
        }
    }
}

pub(crate) const fn progress_label(locale: Locale) -> &'static str {
    pick(
        locale,
        "progress",
        "\u{8fdb}\u{5ea6}",
        "\u{9032}\u{6357}",
        "\u{c9c4}\u{d589}\u{b960}",
    )
}

pub(crate) fn progress_value(
    removed: u64,
    bytes: &str,
    locale: Locale,
) -> String {
    match locale {
        Locale::En => format!("{removed} removed \u{00b7} {bytes} to free"),
        Locale::Zh => format!(
            "\u{5df2}\u{6e05}\u{7406} {removed} \u{9879} \u{00b7} \u{5171} {bytes}"
        ),
        Locale::Ja => {
            format!("{removed} \u{4ef6}\u{524a}\u{9664} \u{00b7} {bytes}")
        }
        Locale::Ko => {
            format!("{removed}\u{ac1c} \u{c0ad}\u{c81c} \u{00b7} {bytes}")
        }
    }
}

pub(crate) const fn stop_hint(locale: Locale) -> &'static str {
    pick(
        locale,
        "stop after the current item",
        "\u{5904}\u{7406}\u{5b8c}\u{5f53}\u{524d}\u{9879}\u{76ee}\u{540e}\u{505c}\u{6b62}",
        "\u{73fe}\u{5728}\u{306e}\u{9805}\u{76ee}\u{5b8c}\u{4e86}\u{5f8c}\u{306b}\u{505c}\u{6b62}",
        "\u{d604}\u{c7ac} \u{d56d}\u{baa9} \u{c644}\u{b8cc} \u{d6c4} \u{c911}\u{c9c0}",
    )
}

pub(crate) const fn done_title(locale: Locale) -> &'static str {
    pick(
        locale,
        "Done",
        "\u{5b8c}\u{6210}",
        "\u{5b8c}\u{4e86}",
        "\u{c644}\u{b8cc}",
    )
}

pub(crate) const fn done_subtitle(locale: Locale) -> &'static str {
    pick(
        locale,
        "removal finished",
        "\u{6e05}\u{7406}\u{5df2}\u{5b8c}\u{6210}",
        "\u{524a}\u{9664}\u{304c}\u{5b8c}\u{4e86}\u{3057}\u{307e}\u{3057}\u{305f}",
        "\u{c0ad}\u{c81c}\u{ac00} \u{c644}\u{b8cc}\u{b418}\u{c5c8}\u{c2b5}\u{b2c8}\u{b2e4}",
    )
}

pub(crate) const fn stat_removed(locale: Locale) -> &'static str {
    pick(
        locale,
        "removed",
        "\u{5df2}\u{6e05}\u{7406}",
        "\u{524a}\u{9664}\u{6e08}\u{307f}",
        "\u{c0ad}\u{c81c}\u{b428}",
    )
}

pub(crate) fn stat_removed_value(count: u64, locale: Locale) -> String {
    item_count_u64(count, locale)
}

pub(crate) const fn stat_bytes_claimed(locale: Locale) -> &'static str {
    pick(
        locale,
        "bytes claimed",
        "\u{6e05}\u{7406}\u{5927}\u{5c0f}",
        "\u{524a}\u{9664}\u{30b5}\u{30a4}\u{30ba}",
        "\u{c0ad}\u{c81c} \u{c6a9}\u{b7c9}",
    )
}

pub(crate) const fn stat_failed(locale: Locale) -> &'static str {
    pick(
        locale,
        "failed",
        "\u{5931}\u{8d25}",
        "\u{5931}\u{6557}",
        "\u{c2e4}\u{d328}",
    )
}

pub(crate) const fn stat_volume_freed(locale: Locale) -> &'static str {
    pick(
        locale,
        "volume freed",
        "\u{5377}\u{5b9e}\u{9645}\u{91ca}\u{653e}",
        "\u{89e3}\u{653e}\u{3055}\u{308c}\u{305f}\u{5bb9}\u{91cf}",
        "\u{c2e4}\u{c81c} \u{d655}\u{bcf4} \u{c6a9}\u{b7c9}",
    )
}

pub(crate) const fn done_stale_note(locale: Locale) -> &'static str {
    pick(
        locale,
        "Scan cache cleared. Return to Explore to rescan the disk and refresh \
         the treemap.",
        "扫描缓存已清除。点击下方按钮返回首页后将重新扫描磁盘以刷新视图。",
        "スキャンキャッシュをクリアしました。ホームに戻るとディスクを再スキャンしてツリーマップを更新します。",
        "스캔 캐시가 초기화되었습니다. 홈으로 돌아가면 디스크를 다시 스캔하여 트리맵을 새로 고칩니다.",
    )
}

pub(crate) const fn done_return_and_rescan(locale: Locale) -> &'static str {
    pick(
        locale,
        "Back & rescan",
        "返回并重新扫描",
        "戻って再スキャン",
        "돌아가서 다시 스캔",
    )
}

pub(crate) const fn done_return_and_rescan_hint(
    locale: Locale,
) -> &'static str {
    pick(
        locale,
        "back & rescan",
        "返回并重新扫描",
        "戻って再スキャン",
        "돌아가서 다시 스캔",
    )
}

pub(crate) const fn empty_trash_button(locale: Locale) -> &'static str {
    pick(
        locale,
        "Empty Trash",
        "清空回收站",
        "ゴミ箱を空にする",
        "휴지통 비우기",
    )
}

pub(crate) const fn empty_trash_dialog_title(locale: Locale) -> &'static str {
    pick(
        locale,
        "Empty the Trash permanently?",
        "确定要清空回收站？",
        "ゴミ箱を完全に空にしますか？",
        "휴지통을 영구적으로 비울까요?",
    )
}

pub(crate) const fn empty_trash_dialog_body(locale: Locale) -> &'static str {
    pick(
        locale,
        "All items in the system Trash / Recycle Bin across local volumes will \
         be permanently deleted to reclaim disk space. This cannot be undone.",
        "本地卷上的系统回收站内容将被永久删除以立即释放磁盘空间，此操作无法撤销。",
        "ローカルボリュームのゴミ箱内の項目が完全に削除され、ディスク容量がすぐに解放されます。この操作は取り消せません。",
        "로컬 볼륨의 휴지통 항목이 영구 삭제되어 디스크 공간이 즉시 확보됩니다. 이 작업은 되돌릴 수 없습니다.",
    )
}

pub(crate) const fn empty_trash_confirm(locale: Locale) -> &'static str {
    pick(locale, "Empty Trash", "清空回收站", "空にする", "비우기")
}

pub(crate) const fn what_could_not_be_removed(locale: Locale) -> &'static str {
    pick(
        locale,
        "what could not be removed",
        "\u{672a}\u{80fd}\u{6e05}\u{7406}\u{7684}\u{9879}\u{76ee}",
        "\u{524a}\u{9664}\u{3067}\u{304d}\u{306a}\u{304b}\u{3063}\u{305f}\u{9805}\u{76ee}",
        "\u{c0ad}\u{c81c}\u{d558}\u{c9c0} \u{babb}\u{d55c} \u{d56d}\u{baa9}",
    )
}

pub(crate) const fn continue_hint(locale: Locale) -> &'static str {
    pick(
        locale,
        "continue",
        "\u{7ee7}\u{7eed}",
        "\u{7d9a}\u{884c}",
        "\u{acc4}\u{c18d}",
    )
}

pub(crate) const fn history_back_label(locale: Locale) -> &'static str {
    pick(
        locale,
        "Back",
        "\u{540e}\u{9000}",
        "\u{623b}\u{308b}",
        "\u{b4a4}\u{b85c}",
    )
}

pub(crate) const fn history_back_keys(locale: Locale) -> &'static str {
    pick(
        locale,
        "alt \u{2190} \u{00b7} side button",
        "alt \u{2190} \u{00b7} \u{9f20}\u{6807}\u{4fa7}\u{952e}",
        "alt \u{2190} \u{00b7} \u{30b5}\u{30a4}\u{30c9}\u{30dc}\u{30bf}\u{30f3}",
        "alt \u{2190} \u{00b7} \u{ce21}\u{ba74} \u{bc84}\u{d2bc}",
    )
}

pub(crate) const fn history_forward_label(locale: Locale) -> &'static str {
    pick(
        locale,
        "Forward",
        "\u{524d}\u{8fdb}",
        "\u{9032}\u{3080}",
        "\u{c55e}\u{c73c}\u{b85c}",
    )
}

pub(crate) const fn history_forward_keys(locale: Locale) -> &'static str {
    pick(
        locale,
        "alt \u{2192} \u{00b7} side button",
        "alt \u{2192} \u{00b7} \u{9f20}\u{6807}\u{4fa7}\u{952e}",
        "alt \u{2192} \u{00b7} \u{30b5}\u{30a4}\u{30c9}\u{30dc}\u{30bf}\u{30f3}",
        "alt \u{2192} \u{00b7} \u{ce21}\u{ba74} \u{bc84}\u{d2bc}",
    )
}
