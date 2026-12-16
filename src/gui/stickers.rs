use super::*;

// ---------------------------------------------------------------------------
// Sticker Presets & State Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StickerTab {
    Popular,
    Emoji,
    Onion,
    Pack(u64),
    Search,
    Store,
    Gif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreadFilter {
    All,
    Other,
    Direct,
    Groups,
    Strangers,
}

impl ThreadFilter {
    pub(super) fn to_inbox_filter(self) -> crate::chat::InboxTabFilter {
        match self {
            Self::All => crate::chat::InboxTabFilter::AllOrPriority,
            Self::Other => crate::chat::InboxTabFilter::Other,
            Self::Direct | Self::Strangers => crate::chat::InboxTabFilter::Direct,
            Self::Groups => crate::chat::InboxTabFilter::Groups,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PresetSticker {
    pub(super) sticker_id: u64,
    pub(super) cate_id: u64,
    pub(super) sticker_type: u32,
    pub(super) label: &'static str,
}

/// Built-in featured Zalo sticker packs (`(cate_id, title)`).
pub(super) const AMI_FAT_CAT_CATE_ID: u64 = 99901;

pub(super) const AMI_FAT_CAT_ITEMS: &[(u64, &str, &[u8], &[u8])] = &[
    (999001, "01. Múa bụng cười hả hê", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_01.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_01.gif")),
    (999002, "02. Cúi chào tạm biệt (Bye)", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_02.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_02.gif")),
    (999003, "03. Xoa tay cười gian xảo", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_03.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_03.gif")),
    (999004, "04. Cười tít mắt cute", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_04.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_04.gif")),
    (999005, "05. Dậm chân giận dỗi", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_05.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_05.gif")),
    (999006, "06. Bắn tim yêu thương", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_06.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_06.gif")),
    (999007, "07. Khóc nức nở dưới vòi sen", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_07.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_07.gif")),
    (999008, "08. Nằm bẹp thở dài", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_08.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_08.gif")),
    (999009, "09. Mắt lấp lánh cầu xin", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_09.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_09.gif")),
    (999010, "10. Chống cằm mắt long lanh", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_10.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_10.gif")),
    (999011, "11. Ngửa cổ cười nắc nẻ", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_11.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_11.gif")),
    (999012, "12. Liếc xéo khó chịu", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_12.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_12.gif")),
    (999013, "13. Bò lết lén lút", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_13.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_13.gif")),
    (999014, "14. Ngồi trước bát ăn mặt kiêu", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_14.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_14.gif")),
    (999015, "15. Nhảy lắc mông rung lắc", include_bytes!("../assets/ami_fat_cat/ami_fat_cat_15.png"), include_bytes!("../assets/ami_fat_cat/ami_fat_cat_15.gif")),
];

pub(super) fn get_ami_fat_cat_gif(sticker_id: u64) -> Option<(&'static str, &'static [u8], &'static [u8])> {
    AMI_FAT_CAT_ITEMS
        .iter()
        .find(|&&(sid, _, _, _)| sid == sticker_id)
        .map(|&(_, label, png, gif)| (label, png, gif))
}

pub(super) const FEATURED_PACK_TABS: &[(u64, &str)] = &[
    (AMI_FAT_CAT_CATE_ID, "Mèo Ami Bụng Bự (GIF)"),
    (61900, "Zapy Dô Tri"),
    (12815, "Bé Hai"),
    (12748, "Cò Lõ Đi Làm"),
    (12705, "Mèo Meon"),
    (12718, "Gấu Cay"),
    (12045, "Zameo"),
    (11150, "Bé Dúi"),
    (10186, "Đậu Đỏ"),
    (10177, "Heo Luci"),
    (10117, "Chó Toto"),
];

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct CustomStickerPack {
    pub(super) cate_id: u64,
    pub(super) name: String,
    pub(super) sticker_ids: Vec<u64>,
    #[serde(default = "default_sticker_type_7")]
    pub(super) sticker_type: u32,
}

fn default_sticker_type_7() -> u32 {
    7
}

pub(super) fn load_custom_sticker_packs() -> Vec<CustomStickerPack> {
    std::fs::read_to_string("custom_stickers.json")
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<CustomStickerPack>>(&s).ok())
        .unwrap_or_default()
}

pub(super) fn export_custom_stickers_template(path: &str) -> std::io::Result<()> {
    let sample = vec![CustomStickerPack {
        cate_id: 99001,
        name: "Custom Pack Mẫu".into(),
        sticker_ids: vec![98930, 98931, 98932, 101001, 101002],
        sticker_type: 7,
    }];
    let text = serde_json::to_string_pretty(&sample).unwrap_or_default();
    std::fs::write(path, text)
}

pub(super) fn builtin_pack_stickers(cate_id: u64) -> Option<Vec<crate::chat::StickerItem>> {
    if cate_id == AMI_FAT_CAT_CATE_ID {
        return Some(
            AMI_FAT_CAT_ITEMS
                .iter()
                .map(|&(sid, label, _, _)| crate::chat::StickerItem {
                    sticker_id: sid,
                    cate_id: AMI_FAT_CAT_CATE_ID,
                    sticker_type: 7,
                    label: label.to_string(),
                })
                .collect(),
        );
    }
    for custom in load_custom_sticker_packs() {
        if custom.cate_id == cate_id {
            return Some(
                custom
                    .sticker_ids
                    .into_iter()
                    .enumerate()
                    .map(|(i, sid)| crate::chat::StickerItem {
                        sticker_id: sid,
                        cate_id: custom.cate_id,
                        sticker_type: custom.sticker_type,
                        label: format!("{} #{}", custom.name, i + 1),
                    })
                    .collect(),
            );
        }
    }
    let (name, ids): (&str, Vec<u64>) = match cate_id {
        61900 => ("Zapy Dô Tri", (98930..=98941).collect()),
        12815 => ("Bé Hai", (101001..=101030).collect()),
        12748 => ("Cò Lõ Đi Làm", (99978..=99997).collect()),
        12705 => ("Mèo Meon", (99278..=99293).collect()),
        12718 => ("Gấu Cay", (99486..=99501).collect()),
        12045 => (
            "Zameo Rốn Lồi",
            (47614..=47624).chain(47626..=47633).collect(),
        ),
        11150 => ("Bé Dúi", (34107..=34110).chain(34827..=34837).collect()),
        10186 => ("Đậu Đỏ", (18974..=18995).collect()),
        10177 => ("Heo Luci", (18847..=18871).collect()),
        10117 => ("Chó Toto", (17745..=17764).collect()),
        _ => return None,
    };
    Some(
        ids.into_iter()
            .enumerate()
            .map(|(i, sid)| crate::chat::StickerItem {
                sticker_id: sid,
                cate_id,
                sticker_type: 7,
                label: format!("{name} #{}", i + 1),
            })
            .collect(),
    )
}

pub(super) const POPULAR_STICKERS: &[PresetSticker] = &[
    PresetSticker { sticker_id: 999001, cate_id: AMI_FAT_CAT_CATE_ID, sticker_type: 7, label: "Mèo Ami Múa bụng" },
    PresetSticker { sticker_id: 999006, cate_id: AMI_FAT_CAT_CATE_ID, sticker_type: 7, label: "Mèo Ami Bắn tim" },
    PresetSticker { sticker_id: 999007, cate_id: AMI_FAT_CAT_CATE_ID, sticker_type: 7, label: "Mèo Ami Khóc" },
    PresetSticker { sticker_id: 999015, cate_id: AMI_FAT_CAT_CATE_ID, sticker_type: 7, label: "Mèo Ami Lắc mông" },
    PresetSticker { sticker_id: 18009, cate_id: 10130, sticker_type: 7, label: "Xin chào" },
    PresetSticker { sticker_id: 21458, cate_id: 10302, sticker_type: 7, label: "Vẫy tay" },
    PresetSticker { sticker_id: 21459, cate_id: 10302, sticker_type: 7, label: "Vui vẻ" },
    PresetSticker { sticker_id: 21460, cate_id: 10302, sticker_type: 7, label: "Thả tim" },
    PresetSticker { sticker_id: 21461, cate_id: 10302, sticker_type: 7, label: "Cười lớn" },
    PresetSticker { sticker_id: 21462, cate_id: 10302, sticker_type: 7, label: "Hóng" },
    PresetSticker { sticker_id: 21463, cate_id: 10302, sticker_type: 7, label: "Ngạc nhiên" },
    PresetSticker { sticker_id: 21464, cate_id: 10302, sticker_type: 7, label: "Cảm ơn" },
    PresetSticker { sticker_id: 16713, cate_id: 10047, sticker_type: 7, label: "Hello" },
    PresetSticker { sticker_id: 18869, cate_id: 10177, sticker_type: 7, label: "OK" },
    PresetSticker { sticker_id: 19773, cate_id: 10233, sticker_type: 7, label: "Tuyệt" },
    PresetSticker { sticker_id: 17751, cate_id: 10117, sticker_type: 7, label: "Yêu thương" },
    PresetSticker { sticker_id: 18910, cate_id: 10183, sticker_type: 7, label: "Haha" },
    PresetSticker { sticker_id: 20695, cate_id: 10275, sticker_type: 7, label: "Chơi game" },
    PresetSticker { sticker_id: 19949, cate_id: 10242, sticker_type: 7, label: "Mèo con" },
    PresetSticker { sticker_id: 394, cate_id: 14, sticker_type: 7, label: "Chào bạn" },
    PresetSticker { sticker_id: 98930, cate_id: 61900, sticker_type: 7, label: "Zapy Xin chào" },
    PresetSticker { sticker_id: 101001, cate_id: 12815, sticker_type: 7, label: "Bé Hai #1" },
    PresetSticker { sticker_id: 99978, cate_id: 12748, sticker_type: 7, label: "Cò Lõ #1" },
    PresetSticker { sticker_id: 99278, cate_id: 12705, sticker_type: 7, label: "Mèo Meon #1" },
    PresetSticker { sticker_id: 99486, cate_id: 12718, sticker_type: 7, label: "Gấu Cay #1" },
    PresetSticker { sticker_id: 47614, cate_id: 12045, sticker_type: 7, label: "Zameo #1" },
    PresetSticker { sticker_id: 34107, cate_id: 11150, sticker_type: 7, label: "Bé Dúi #1" },
    PresetSticker { sticker_id: 18974, cate_id: 10186, sticker_type: 7, label: "Đậu Đỏ #1" },
];

pub(super) const ONION_STICKERS: &[PresetSticker] = &[
    PresetSticker { sticker_id: 1, cate_id: 0, sticker_type: 7, label: "Củ hành #1" },
    PresetSticker { sticker_id: 2, cate_id: 0, sticker_type: 7, label: "Củ hành #2" },
    PresetSticker { sticker_id: 3, cate_id: 0, sticker_type: 7, label: "Củ hành #3" },
    PresetSticker { sticker_id: 4, cate_id: 0, sticker_type: 7, label: "Củ hành #4" },
    PresetSticker { sticker_id: 5, cate_id: 0, sticker_type: 7, label: "Củ hành #5" },
    PresetSticker { sticker_id: 6, cate_id: 0, sticker_type: 7, label: "Củ hành #6" },
    PresetSticker { sticker_id: 7, cate_id: 0, sticker_type: 7, label: "Củ hành #7" },
    PresetSticker { sticker_id: 8, cate_id: 0, sticker_type: 7, label: "Củ hành #8" },
    PresetSticker { sticker_id: 9, cate_id: 0, sticker_type: 7, label: "Củ hành #9" },
    PresetSticker { sticker_id: 10, cate_id: 0, sticker_type: 7, label: "Củ hành #10" },
    PresetSticker { sticker_id: 11, cate_id: 0, sticker_type: 7, label: "Củ hành #11" },
    PresetSticker { sticker_id: 12, cate_id: 0, sticker_type: 7, label: "Củ hành #12" },
    PresetSticker { sticker_id: 13, cate_id: 0, sticker_type: 7, label: "Củ hành #13" },
    PresetSticker { sticker_id: 14, cate_id: 0, sticker_type: 7, label: "Củ hành #14" },
    PresetSticker { sticker_id: 15, cate_id: 0, sticker_type: 7, label: "Củ hành #15" },
    PresetSticker { sticker_id: 16, cate_id: 0, sticker_type: 7, label: "Củ hành #16" },
    PresetSticker { sticker_id: 17, cate_id: 0, sticker_type: 7, label: "Củ hành #17" },
    PresetSticker { sticker_id: 18, cate_id: 0, sticker_type: 7, label: "Củ hành #18" },
    PresetSticker { sticker_id: 19, cate_id: 0, sticker_type: 7, label: "Củ hành #19" },
    PresetSticker { sticker_id: 20, cate_id: 0, sticker_type: 7, label: "Củ hành #20" },
    PresetSticker { sticker_id: 21, cate_id: 0, sticker_type: 7, label: "Củ hành #21" },
    PresetSticker { sticker_id: 22, cate_id: 0, sticker_type: 7, label: "Củ hành #22" },
    PresetSticker { sticker_id: 23, cate_id: 0, sticker_type: 7, label: "Củ hành #23" },
    PresetSticker { sticker_id: 24, cate_id: 0, sticker_type: 7, label: "Củ hành #24" },
    PresetSticker { sticker_id: 25, cate_id: 0, sticker_type: 7, label: "Củ hành #25" },
    PresetSticker { sticker_id: 26, cate_id: 0, sticker_type: 7, label: "Củ hành #26" },
    PresetSticker { sticker_id: 27, cate_id: 0, sticker_type: 7, label: "Củ hành #27" },
    PresetSticker { sticker_id: 28, cate_id: 0, sticker_type: 7, label: "Củ hành #28" },
    PresetSticker { sticker_id: 29, cate_id: 0, sticker_type: 7, label: "Củ hành #29" },
    PresetSticker { sticker_id: 30, cate_id: 0, sticker_type: 7, label: "Củ hành #30" },
];

/// Instant contextual sticker suggestions mapped from Vietnamese/English keywords, emoticons, and emojis.
/// Returns `(canonical_api_keyword, instant_preset_stickers)`.
pub(super) fn instant_contextual_stickers(raw_input: &str) -> Option<(&'static str, Vec<crate::chat::StickerItem>)> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return None;
    }
    if let Some(hit) = instant_contextual_stickers_exact(trimmed) {
        return Some(hit);
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() >= 2 && words.len() <= 6 {
        let tail2 = format!("{} {}", words[words.len() - 2], words[words.len() - 1]);
        if let Some(hit) = instant_contextual_stickers_exact(&tail2) {
            return Some(hit);
        }
        if let Some(hit) = instant_contextual_stickers_exact(words[words.len() - 1]) {
            return Some(hit);
        }
        let head2 = format!("{} {}", words[0], words[1]);
        if let Some(hit) = instant_contextual_stickers_exact(&head2) {
            return Some(hit);
        }
        if let Some(hit) = instant_contextual_stickers_exact(words[0]) {
            return Some(hit);
        }
    }
    None
}

pub(super) fn instant_contextual_stickers_exact(trimmed: &str) -> Option<(&'static str, Vec<crate::chat::StickerItem>)> {
    let low = trimmed.to_lowercase();
    let folded = fold_vn_search(trimmed);
    let has_vn_diacritics = low != folded;

    // Match Zalo PC's `getSuggestionFromSentencesV2`:
    // - If input contains Vietnamese diacritics (`has_vn_diacritics == true`), only match exact accented
    //   Vietnamese phrases (`low`) so unfinished Telex states like `"buôn"` (before pressing `f` -> `"buồn"`)
    //   never prematurely trigger `"buon"`.
    // - If input is plain ASCII (`has_vn_diacritics == false`), match unaccented ASCII keywords (`low`).
    let (api_kw, label_prefix, pairs): (&'static str, &'static str, &[(u64, u64)]) = match low.as_str() {
        "🙂" | "😊" | "☺️" | "🙃" | ":)" | ":-)" | ":3" | "^^" | ":>" => (
            ":)",
            "Mỉm cười",
            &[
                (12685, 98981),
                (12815, 101002),
                (12748, 99980),
                (12705, 99279),
                (11978, 46575),
                (11954, 46182),
                (11934, 45835),
                (11870, 44809),
                (11807, 43863),
                (11659, 41251),
                (11150, 34827),
                (10302, 21459),
            ],
        ),
        "🙁" | "☹️" | "☹" | "😢" | "😭" | "😞" | "😔" | "🥺" | "🥹" | ":(" | ":((" | ":-(( "
        | ":-(" | "t_t" => (
            "buon",
            "Buồn",
            &[
                (12815, 101012),
                (12748, 99985),
                (12556, 50348),
                (12334, 49778),
                (12238, 49500),
                (12013, 47156),
                (11978, 46576),
                (11955, 46210),
                (11938, 45902),
                (11917, 45594),
                (10302, 21456),
            ],
        ),
        "😂" | "🤣" | "😆" | "😄" | "😁" | "=))" | "=)))" | ":))" | ":)))" | ":v" => (
            "haha",
            "Haha",
            &[
                (12686, 99001),
                (12685, 98981),
                (12334, 49787),
                (12244, 49561),
                (12059, 47856),
                (12048, 47668),
                (12045, 47617),
                (12022, 47275),
                (12017, 47228),
                (12013, 47154),
                (10302, 21461),
                (10183, 18910),
            ],
        ),
        "❤️" | "❤" | "💕" | "💖" | "💘" | "💗" | "💓" | "😍" | "🥰" | "😘" | "<3" | ":*"
        | ":-*" => (
            "yêu",
            "Yêu thương",
            &[
                (12556, 50344),
                (12334, 49774),
                (12017, 47227),
                (12013, 47147),
                (11986, 46709),
                (10939, 30474),
                (10751, 27695),
                (10302, 21460),
                (10117, 17751),
            ],
        ),
        "👍" | "👌" | "✅" | "💯" | "🤝" | "/-strong" => (
            "ok",
            "OK",
            &[
                (61900, 98936),
                (12778, 100425),
                (12748, 99981),
                (12676, 50745),
                (12646, 50589),
                (12556, 50345),
                (12334, 49789),
                (12238, 49497),
                (10233, 19773),
                (10177, 18869),
            ],
        ),
        "😠" | "😡" | "🤬" | "😤" | ":-h" => (
            "giận",
            "Giận",
            &[
                (61900, 98933),
                (12686, 98993),
                (12052, 47748),
                (11917, 45599),
                (11906, 45422),
                (11454, 38359),
            ],
        ),
        "..." | "...." | "....." | "......" | "-_-" | "==" | "=.=" | "😐" | "😑" | "🙄"
        | "😒" => (
            "....",
            "Cạn lời",
            &[
                (12740, 99857),
                (12334, 49777),
                (12013, 47155),
                (11917, 45601),
                (11788, 43550),
                (10398, 23044),
                (10313, 21646),
            ],
        ),
        "?" | "??" | "???" | "🤔" | "😮" | "😲" | "😯" | "@@" | "👀" => (
            "??",
            "Thắc mắc",
            &[
                (12748, 99990),
                (12738, 99830),
                (12686, 98999),
                (12676, 50751),
                (12616, 50519),
                (12334, 49780),
                (12238, 49515),
                (12013, 47158),
                (10302, 21463),
            ],
        ),
        "😴" | "😪" | "🥱" | "💤" => (
            "ngu ngon",
            "Ngủ ngon",
            &[
                (12778, 100431),
                (11986, 46713),
                (11962, 46332),
                (11956, 46226),
                (11949, 46092),
                (11819, 44048),
                (11659, 41263),
                (10233, 19792),
            ],
        ),
        "🙏" => (
            "cam on",
            "Cảm ơn",
            &[
                (12778, 100433),
                (12694, 99120),
                (61900, 98932),
                (12238, 49507),
                (12013, 47153),
                (11986, 46706),
                (10302, 21464),
            ],
        ),
        "👋" => (
            "hi",
            "Xin chào",
            &[
                (61900, 98930),
                (12778, 100421),
                (12713, 99407),
                (12676, 50746),
                (12238, 49510),
                (12045, 47621),
                (12013, 47160),
                (10302, 21458),
            ],
        ),
        "🥳" | "🎉" | "🎊" | "🎂" => (
            "chuc mung",
            "Chúc mừng",
            &[
                (12713, 99406),
                (12694, 99113),
                (12238, 49511),
                (12048, 47666),
                (12013, 47161),
                (11978, 46570),
                (11954, 46193),
                (10233, 19787),
            ],
        ),
        _ if has_vn_diacritics => match low.as_str() {
            "chào" | "xin chào" | "chào bạn" | "chào anh" | "chào chị" | "chào em"
            | "hế lô" => (
                "hi",
                "Xin chào",
                &[
                    (61900, 98930),
                    (12778, 100421),
                    (12713, 99407),
                    (12676, 50746),
                    (12646, 50594),
                    (12238, 49510),
                    (12045, 47621),
                    (12013, 47160),
                    (10302, 21458),
                    (10130, 18009),
                ],
            ),
            "cười" | "vui quá" | "mắc cười" | "buồn cười" => (
                "haha",
                "Haha",
                &[
                    (12686, 99001),
                    (12685, 98981),
                    (12334, 49787),
                    (12244, 49561),
                    (12059, 47856),
                    (12048, 47668),
                    (12045, 47617),
                    (12017, 47228),
                    (12013, 47154),
                    (10302, 21461),
                    (10183, 18910),
                ],
            ),
            "ừ" | "ờ" | "vâng" | "dạ" | "ok chị" | "oke chị" | "tuyệt" | "chuẩn"
            | "được" => (
                "ok",
                "OK",
                &[
                    (61900, 98936),
                    (12778, 100425),
                    (12748, 99981),
                    (12676, 50745),
                    (12646, 50589),
                    (12556, 50345),
                    (12334, 49789),
                    (12238, 49497),
                    (10233, 19773),
                    (10177, 18869),
                ],
            ),
            "cảm ơn" | "cám ơn" | "cảm ơn bạn" | "cảm ơn anh" | "cảm ơn chị"
            | "cảm ơn em" | "cảm ơn nhiều" => (
                "cam on",
                "Cảm ơn",
                &[
                    (12778, 100433),
                    (12694, 99120),
                    (61900, 98932),
                    (12238, 49507),
                    (12017, 47226),
                    (12013, 47153),
                    (11986, 46706),
                    (10302, 21464),
                ],
            ),
            "yêu" | "thương" | "nhớ" | "nhớ quá" | "thả tim" => (
                "yêu",
                "Yêu thương",
                &[
                    (12556, 50344),
                    (12334, 49774),
                    (12017, 47227),
                    (12013, 47147),
                    (11986, 46709),
                    (10939, 30474),
                    (10751, 27695),
                    (10302, 21460),
                    (10117, 17751),
                ],
            ),
            "buồn" | "buồn quá" | "khóc" | "chán" | "chán quá" | "tủi thân" => (
                "buon",
                "Buồn",
                &[
                    (12815, 101012),
                    (12748, 99985),
                    (12556, 50348),
                    (12334, 49778),
                    (12238, 49500),
                    (12013, 47156),
                    (11978, 46576),
                    (11955, 46210),
                    (11938, 45902),
                    (10302, 21456),
                ],
            ),
            "xin lỗi" => (
                "xin loi",
                "Xin lỗi",
                &[
                    (61900, 98931),
                    (10601, 25586),
                    (10398, 23046),
                    (10233, 19779),
                ],
            ),
            "giận" | "tức" | "bực" | "bực mình" | "giận dỗi" => (
                "giận",
                "Giận",
                &[
                    (61900, 98933),
                    (12686, 98993),
                    (12052, 47748),
                    (11917, 45599),
                    (11454, 38359),
                ],
            ),
            "ngủ" | "ngủ ngon" | "ngủ ngon nha" | "ngủ ngon nhé" | "buồn ngủ"
            | "đi ngủ" => (
                "ngu ngon",
                "Ngủ ngon",
                &[
                    (12778, 100431),
                    (11986, 46713),
                    (11962, 46332),
                    (11956, 46226),
                    (11949, 46092),
                    (11819, 44048),
                    (11659, 41263),
                    (10233, 19792),
                ],
            ),
            "tạm biệt" | "tạm biệt nhé" => (
                "tam biet",
                "Tạm biệt",
                &[
                    (12045, 47622),
                    (11986, 46710),
                    (11969, 46452),
                    (11960, 46294),
                    (11956, 46225),
                    (11949, 46100),
                    (11901, 45345),
                    (10233, 19791),
                ],
            ),
            "ngạc nhiên" | "hóng" | "ảo thật" => (
                "wow",
                "Ngạc nhiên",
                &[
                    (11786, 43523),
                    (11482, 38578),
                    (11150, 34109),
                    (10939, 30474),
                    (10606, 25682),
                    (10302, 21462),
                    (10302, 21463),
                    (10117, 17757),
                ],
            ),
            "chúc mừng" | "sinh nhật" | "tết" => (
                "chuc mung",
                "Chúc mừng",
                &[
                    (12713, 99406),
                    (12694, 99113),
                    (12238, 49511),
                    (12048, 47666),
                    (12013, 47161),
                    (11978, 46570),
                    (11954, 46193),
                    (10233, 19787),
                ],
            ),
            "đói" | "đói bụng" | "đói quá" | "ăn" | "ăn cơm" | "nhậu" | "đi nhậu"
            | "cà phê" => (
                "đói",
                "Ăn uống",
                &[
                    (12778, 100422),
                    (11819, 44039),
                    (11454, 38361),
                    (10939, 30489),
                    (10799, 28642),
                    (10786, 28362),
                    (10655, 26307),
                    (10653, 26271),
                    (10242, 20065),
                ],
            ),
            "mèo" | "mèo ami" | "mèo béo" | "mèo bụng bự" => (
                "mèo",
                "Mèo Ami",
                &[
                    (AMI_FAT_CAT_CATE_ID, 999001),
                    (AMI_FAT_CAT_CATE_ID, 999002),
                    (AMI_FAT_CAT_CATE_ID, 999003),
                    (AMI_FAT_CAT_CATE_ID, 999004),
                    (AMI_FAT_CAT_CATE_ID, 999005),
                    (AMI_FAT_CAT_CATE_ID, 999006),
                    (AMI_FAT_CAT_CATE_ID, 999007),
                    (AMI_FAT_CAT_CATE_ID, 999008),
                    (AMI_FAT_CAT_CATE_ID, 999009),
                    (AMI_FAT_CAT_CATE_ID, 999010),
                    (AMI_FAT_CAT_CATE_ID, 999011),
                    (AMI_FAT_CAT_CATE_ID, 999012),
                    (AMI_FAT_CAT_CATE_ID, 999013),
                    (AMI_FAT_CAT_CATE_ID, 999014),
                    (AMI_FAT_CAT_CATE_ID, 999015),
                ],
            ),
            _ => return None,
        },
        _ => match low.as_str() {
            "hi" | "hii" | "hiii" | "hello" | "helo" | "he lo" | "chao" | "xin chao"
            | "chao ban" | "hi ban" | "hi anh" | "hi chi" | "hi em" | "hello anh"
            | "hello chi" | "hello em" | "alo" => (
                "hi",
                "Xin chào",
                &[
                    (61900, 98930),
                    (12778, 100421),
                    (12713, 99407),
                    (12676, 50746),
                    (12646, 50594),
                    (12238, 49510),
                    (12045, 47621),
                    (12013, 47160),
                    (10302, 21458),
                    (10130, 18009),
                ],
            ),
            "haha" | "hahaha" | "hihi" | "hihihi" | "hehe" | "hoho" | "kaka" | "cuoi"
            | "vui" | "vui qua" | "mac cuoi" | "buon cuoi" => (
                "haha",
                "Haha",
                &[
                    (12686, 99001),
                    (12685, 98981),
                    (12334, 49787),
                    (12244, 49561),
                    (12059, 47856),
                    (12048, 47668),
                    (12045, 47617),
                    (12017, 47228),
                    (12013, 47154),
                    (10302, 21461),
                    (10183, 18910),
                ],
            ),
            "ok" | "oke" | "okay" | "oki" | "okie" | "uk" | "uh" | "uhm" | "um" | "vang"
            | "da" | "ok anh" | "ok chi" | "ok em" | "oke anh" | "oke em" | "tuyet"
            | "chuan" | "duoc" => (
                "ok",
                "OK",
                &[
                    (61900, 98936),
                    (12778, 100425),
                    (12748, 99981),
                    (12676, 50745),
                    (12646, 50589),
                    (12556, 50345),
                    (12334, 49789),
                    (12238, 49497),
                    (10233, 19773),
                    (10177, 18869),
                ],
            ),
            "cam on" | "cam on ban" | "cam on anh" | "cam on chi" | "cam on em"
            | "cam on nhieu" | "thank" | "thanks" | "thank you" | "tks" | "tkss"
            | "thank kiu" => (
                "cam on",
                "Cảm ơn",
                &[
                    (12778, 100433),
                    (12694, 99120),
                    (61900, 98932),
                    (12238, 49507),
                    (12017, 47226),
                    (12013, 47153),
                    (11986, 46706),
                    (10302, 21464),
                ],
            ),
            "yeu" | "iu" | "love" | "love u" | "love you" | "thuong" | "nho" | "nho qua"
            | "tha tim" | "tim" => (
                "yêu",
                "Yêu thương",
                &[
                    (12556, 50344),
                    (12334, 49774),
                    (12017, 47227),
                    (12013, 47147),
                    (11986, 46709),
                    (10939, 30474),
                    (10751, 27695),
                    (10302, 21460),
                    (10117, 17751),
                ],
            ),
            "buon" | "buon qua" | "khoc" | "huhu" | "hic" | "chan" | "chan qua" | "tui than" => (
                "buon",
                "Buồn",
                &[
                    (12815, 101012),
                    (12748, 99985),
                    (12556, 50348),
                    (12334, 49778),
                    (12238, 49500),
                    (12013, 47156),
                    (11978, 46576),
                    (11955, 46210),
                    (11938, 45902),
                    (10302, 21456),
                ],
            ),
            "xin loi" | "sorry" | "sr" | "so ry" => (
                "xin loi",
                "Xin lỗi",
                &[
                    (61900, 98931),
                    (10601, 25586),
                    (10398, 23046),
                    (10233, 19779),
                ],
            ),
            "gian" | "tuc" | "buc" | "buc minh" | "gian doi" | "cay" => (
                "giận",
                "Giận",
                &[
                    (61900, 98933),
                    (12686, 98993),
                    (12052, 47748),
                    (11917, 45599),
                    (11454, 38359),
                ],
            ),
            "ngu" | "ngu ngon" | "ngu ngon nha" | "ngu ngon nhe" | "good night" | "gn"
            | "buon ngu" | "di ngu" => (
                "ngu ngon",
                "Ngủ ngon",
                &[
                    (12778, 100431),
                    (11986, 46713),
                    (11962, 46332),
                    (11956, 46226),
                    (11949, 46092),
                    (11819, 44048),
                    (11659, 41263),
                    (10233, 19792),
                ],
            ),
            "bye" | "byebye" | "good bye" | "goodbye" | "tam biet" | "tam biet nhe"
            | "bibi" | "pp" => (
                "tam biet",
                "Tạm biệt",
                &[
                    (12045, 47622),
                    (11986, 46710),
                    (11969, 46452),
                    (11960, 46294),
                    (11956, 46225),
                    (11949, 46100),
                    (11901, 45345),
                    (10233, 19791),
                ],
            ),
            "wow" | "ngac nhien" | "hong" | "ao that" => (
                "wow",
                "Ngạc nhiên",
                &[
                    (11786, 43523),
                    (11482, 38578),
                    (11150, 34109),
                    (10939, 30474),
                    (10606, 25682),
                    (10302, 21462),
                    (10302, 21463),
                    (10117, 17757),
                ],
            ),
            "chuc mung" | "hpbd" | "sinh nhat" | "happy birthday" | "tet" => (
                "chuc mung",
                "Chúc mừng",
                &[
                    (12713, 99406),
                    (12694, 99113),
                    (12238, 49511),
                    (12048, 47666),
                    (12013, 47161),
                    (11978, 46570),
                    (11954, 46193),
                    (10233, 19787),
                ],
            ),
            "doi" | "doi bung" | "doi qua" | "an" | "an com" | "nhau" | "di nhau" | "cf"
            | "cafe" | "ca phe" => (
                "đói",
                "Ăn uống",
                &[
                    (12778, 100422),
                    (11819, 44039),
                    (11454, 38361),
                    (10939, 30489),
                    (10799, 28642),
                    (10786, 28362),
                    (10655, 26307),
                    (10653, 26271),
                    (10242, 20065),
                ],
            ),
            "ami" | "meo" | "meo ami" | "meo beo" | "cat" => (
                "mèo",
                "Mèo Ami",
                &[
                    (AMI_FAT_CAT_CATE_ID, 999001),
                    (AMI_FAT_CAT_CATE_ID, 999002),
                    (AMI_FAT_CAT_CATE_ID, 999003),
                    (AMI_FAT_CAT_CATE_ID, 999004),
                    (AMI_FAT_CAT_CATE_ID, 999005),
                    (AMI_FAT_CAT_CATE_ID, 999006),
                    (AMI_FAT_CAT_CATE_ID, 999007),
                    (AMI_FAT_CAT_CATE_ID, 999008),
                    (AMI_FAT_CAT_CATE_ID, 999009),
                    (AMI_FAT_CAT_CATE_ID, 999010),
                    (AMI_FAT_CAT_CATE_ID, 999011),
                    (AMI_FAT_CAT_CATE_ID, 999012),
                    (AMI_FAT_CAT_CATE_ID, 999013),
                    (AMI_FAT_CAT_CATE_ID, 999014),
                    (AMI_FAT_CAT_CATE_ID, 999015),
                ],
            ),
            _ => return None,
        },
    };
    let items = pairs
        .iter()
        .enumerate()
        .map(|(idx, &(cate_id, sticker_id))| crate::chat::StickerItem {
            sticker_id,
            cate_id,
            sticker_type: 7,
            label: format!("{label_prefix} #{}", idx + 1),
        })
        .collect();
    Some((api_kw, items))
}

impl ZaloGuiApp {
    pub(super) fn render_sticker_picker_popover(
        &mut self,
        ctx: &egui::Context,
        composer_rect: Rect,
        toggle_btn_rect: Rect,
        thread_id: &str,
        is_group: bool,
        pal: &ThemePalette,
    ) {
        if !self.sticker_store_attempted
            && self.sticker_store_packs.is_empty()
            && !self.sticker_store_loading
        {
            self.sticker_store_loading = true;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::FetchStickerStore);
            }
        }

        if self.sticker_picker_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.sticker_picker_open = false;
            self.composer_focus_pending = true;
        }

        let open_t = self.anim_bool(
            ui_ctx_or(ctx),
            Id::new("sticker_picker_open_anim"),
            self.sticker_picker_open,
            0.14,
        );
        if open_t <= 0.01 && !self.sticker_picker_open {
            self.sticker_picker_last_rect = None;
            return;
        }

        let layout = compute_sticker_popover_layout(
            ctx.screen_rect(),
            composer_rect,
            self.sticker_picker_expanded,
        );
        let y_offset = (1.0 - open_t) * 10.0;
        let anchor_pos = Pos2::new(layout.rect.left(), layout.rect.top() + y_offset);
        let shadow_alpha = if pal.is_dark { 100 } else { 32 };
        let popover_h = layout.rect.height();
        let popover_w = layout.rect.width();

        let area_resp = egui::Area::new(Id::new("zalo_sticker_picker_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor_pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(pal.bg_elevated)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .rounding(Rounding::same(12.0))
                    .shadow(egui::epaint::Shadow {
                        offset: Vec2::new(0.0, 4.0),
                        blur: 14.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(shadow_alpha),
                    })
                    .show(ui, |ui| {
                        ui.set_width(popover_w);
                        ui.set_height(popover_h);
                        ui.spacing_mut().item_spacing.y = 0.0;

                        self.render_sticker_popover_header(ui, pal);
                        ui.painter().hline(
                            ui.max_rect().left()..=ui.max_rect().right(),
                            ui.cursor().top(),
                            Stroke::new(1.0_f32, pal.border),
                        );
                        ui.add_space(1.0);

                        let is_store_mode = self.sticker_tab == StickerTab::Store;
                        let is_emoji_mode = self.sticker_tab == StickerTab::Emoji;
                        let is_gif_mode = self.sticker_tab == StickerTab::Gif;
                        let footer_h = if !is_store_mode && !is_emoji_mode && !is_gif_mode {
                            46.0
                        } else {
                            0.0
                        };
                        let body_h = (ui.available_height() - footer_h).max(120.0);

                        ui.allocate_ui_with_layout(
                            Vec2::new(popover_w, body_h),
                            Layout::top_down(Align::Min),
                            |ui| {
                                egui::Frame::none()
                                    .inner_margin(Margin::symmetric(12.0, 8.0))
                                    .show(ui, |ui| {
                                        ui.set_width((popover_w - 24.0).max(120.0));
                                        ui.set_min_height((body_h - 16.0).max(100.0));
                                        if is_store_mode {
                                            self.render_sticker_store_panel(ui, layout.rect.width(), pal);
                                        } else if is_emoji_mode {
                                            self.render_emoji_tab_panel(ui, layout.rect.width(), pal);
                                        } else if is_gif_mode {
                                            self.render_gif_tab_panel(ui, thread_id, is_group, pal);
                                        } else {
                                            self.render_sticker_body_panel(
                                                ui,
                                                &layout,
                                                thread_id,
                                                is_group,
                                                pal,
                                            );
                                        }
                                    });
                            },
                        );

                        if !is_store_mode && !is_emoji_mode && !is_gif_mode {
                            self.render_sticker_bottom_dock(ui, popover_w, pal);
                        }
                    });
            });

        let actual_rect = area_resp.response.rect;
        self.sticker_picker_last_rect = Some(actual_rect);

        if self.sticker_picker_open && ctx.input(|i| i.pointer.primary_pressed()) {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !actual_rect.contains(pos) && !toggle_btn_rect.contains(pos) {
                    self.sticker_picker_open = false;
                }
            }
        }
    }

    fn render_sticker_popover_header(&mut self, ui: &mut egui::Ui, pal: &ThemePalette) {
        egui::Frame::none()
            .inner_margin(Margin::symmetric(12.0, 7.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let sticker_active = matches!(
                        self.sticker_tab,
                        StickerTab::Popular
                            | StickerTab::Onion
                            | StickerTab::Pack(_)
                            | StickerTab::Search
                    );
                    let emoji_active = self.sticker_tab == StickerTab::Emoji;
                    let store_active = self.sticker_tab == StickerTab::Store;
                    let gif_active = self.sticker_tab == StickerTab::Gif;

                    if sticker_mode_tab_btn(
                        ui,
                        lucide::SPARKLES,
                        "Sticker",
                        sticker_active,
                        pal,
                    )
                    .clicked()
                        && !sticker_active
                    {
                        self.sticker_tab = StickerTab::Popular;
                    }
                    if sticker_mode_tab_btn(ui, lucide::SMILE, "Emoji", emoji_active, pal).clicked()
                    {
                        self.sticker_tab = StickerTab::Emoji;
                    }
                    if sticker_mode_tab_btn(ui, lucide::FILM, "GIF", gif_active, pal).clicked() {
                        self.sticker_tab = StickerTab::Gif;
                    }
                    let store_lbl = if self.sticker_store_packs.is_empty() {
                        "Kho nhãn".to_string()
                    } else {
                        format!("Kho ({})", self.sticker_store_packs.len())
                    };
                    if sticker_mode_tab_btn(ui, lucide::STORE, &store_lbl, store_active, pal)
                        .clicked()
                    {
                        self.sticker_tab = StickerTab::Store;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let (close_rect, close_resp) =
                            ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                        if close_resp.hovered() {
                            ui.painter().rect_filled(
                                close_rect,
                                Rounding::same(6.0),
                                pal.bg_hover,
                            );
                        }
                        draw_lucide_icon(
                            ui.painter(),
                            close_rect.center(),
                            lucide::X,
                            13.5,
                            if close_resp.hovered() {
                                pal.text_primary
                            } else {
                                pal.text_muted
                            },
                        );
                        if close_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text("Đóng (Esc)")
                            .clicked()
                        {
                            self.sticker_picker_open = false;
                            self.composer_focus_pending = true;
                        }

                        let (exp_rect, exp_resp) =
                            ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                        if exp_resp.hovered() {
                            ui.painter().rect_filled(
                                exp_rect,
                                Rounding::same(6.0),
                                pal.bg_hover,
                            );
                        }
                        draw_expand_arrows_icon(
                            ui.painter(),
                            exp_rect.center(),
                            self.sticker_picker_expanded,
                            if exp_resp.hovered() {
                                pal.text_primary
                            } else {
                                pal.text_muted
                            },
                        );
                        if exp_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(if self.sticker_picker_expanded {
                                "Thu gọn khung nhãn dán"
                            } else {
                                "Mở rộng khung nhãn dán"
                            })
                            .clicked()
                        {
                            self.sticker_picker_expanded = !self.sticker_picker_expanded;
                        }
                    });
                });
            });
    }

    fn render_sticker_body_panel(
        &mut self,
        ui: &mut egui::Ui,
        layout: &StickerPopoverLayout,
        thread_id: &str,
        is_group: bool,
        pal: &ThemePalette,
    ) {
        let mut trigger_kw: Option<String> = None;
        let mut clear_search = false;
        let search_outer_w = ui.available_width();

        egui::Frame::none()
            .fill(pal.bg_input)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.set_width((search_outer_w - 18.0).max(120.0));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                    draw_lucide_icon(ui.painter(), ic_r.center(), lucide::SEARCH, 13.0, pal.text_muted);

                    let has_q = !self.sticker_search_query.is_empty();
                    let edit_w = (ui.available_width() - if has_q { 22.0 } else { 4.0 }).max(80.0);
                    let te = egui::TextEdit::singleline(&mut self.sticker_search_query)
                        .frame(false)
                        .hint_text("Tìm nhãn dán (xin chào, cảm ơn, buồn…)")
                        .text_color(pal.text_primary)
                        .font(FontId::proportional(12.5))
                        .desired_width(edit_w);
                    let resp = ui.add(te);
                    if resp.changed() {
                        self.last_sticker_search_edit_at = std::time::Instant::now();
                        if self.sticker_search_query.trim().is_empty() {
                            if self.sticker_tab == StickerTab::Search {
                                self.sticker_tab = StickerTab::Popular;
                            }
                            self.sticker_search_results.clear();
                            self.last_sticker_search_dispatched.clear();
                            self.sticker_search_loading = false;
                        } else {
                            self.sticker_tab = StickerTab::Search;
                        }
                    }
                    let enter = (resp.lost_focus() || resp.has_focus())
                        && ui.input(|i| i.key_pressed(Key::Enter));
                    if enter && !self.sticker_search_query.trim().is_empty() {
                        self.sticker_tab = StickerTab::Search;
                        trigger_kw = Some(self.sticker_search_query.trim().to_string());
                    }

                    if has_q {
                        let (clr_r, clr_resp) =
                            ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                        if clr_resp.hovered() {
                            ui.painter().circle_filled(clr_r.center(), 8.0, pal.bg_hover);
                        }
                        draw_lucide_icon(
                            ui.painter(),
                            clr_r.center(),
                            lucide::X,
                            11.5,
                            if clr_resp.hovered() {
                                pal.text_primary
                            } else {
                                pal.text_muted
                            },
                        );
                        if clr_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text("Xóa từ khóa tìm kiếm")
                            .clicked()
                        {
                            clear_search = true;
                        }
                    }
                });
            });

        if clear_search {
            self.sticker_search_query.clear();
            self.sticker_search_results.clear();
            self.last_sticker_search_dispatched.clear();
            self.sticker_search_loading = false;
            if self.sticker_tab == StickerTab::Search {
                self.sticker_tab = StickerTab::Popular;
            }
        }

        let q_trimmed = self.sticker_search_query.trim().to_string();
        if !q_trimmed.is_empty() {
            if self.sticker_tab != StickerTab::Search {
                self.sticker_tab = StickerTab::Search;
            }
            if trigger_kw.is_none() && q_trimmed != self.last_sticker_search_dispatched {
                let elapsed = self.last_sticker_search_edit_at.elapsed();
                let debounce = Duration::from_millis(200);
                if elapsed >= debounce {
                    trigger_kw = Some(q_trimmed);
                } else {
                    ui.ctx()
                        .request_repaint_after(debounce - elapsed + Duration::from_millis(10));
                }
            }
        }

        if let Some(kw) = trigger_kw {
            self.last_sticker_search_dispatched = kw.clone();
            self.sticker_search_loading = true;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SearchStickers { keyword: kw });
            }
        }

        ui.add_space(6.0);

        match self.sticker_tab {
            StickerTab::Search => {
                if self.sticker_search_query.trim().is_empty() {
                    egui::ScrollArea::horizontal()
                        .id_salt("sticker_search_quick_chips")
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                for chip in [
                                    "xin chào",
                                    "cảm ơn",
                                    "haha",
                                    "ok",
                                    "yêu",
                                    "buồn",
                                    "cố lên",
                                    "ngủ ngon",
                                ] {
                                    let btn = egui::Button::new(
                                        RichText::new(chip).size(11.5).color(pal.text_secondary),
                                    )
                                    .fill(pal.bg_input_track)
                                    .stroke(Stroke::NONE)
                                    .rounding(Rounding::same(11.0))
                                    .min_size(Vec2::new(0.0, 24.0));
                                    if ui
                                        .add(btn)
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        self.sticker_search_query = chip.to_string();
                                        self.last_sticker_search_dispatched = chip.to_string();
                                        self.sticker_search_loading = true;
                                        if let Some(tx) = WORKER_TX.get() {
                                            let _ = tx.send(WorkerCmd::SearchStickers {
                                                keyword: chip.to_string(),
                                            });
                                        }
                                    }
                                }
                            });
                        });
                    ui.add_space(6.0);
                }
                let items = self.sticker_search_results.clone();
                if self.sticker_search_loading {
                    ui.vertical_centered(|ui| {
                        ui.add_space(48.0);
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Đang tìm nhãn dán phù hợp…")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    });
                } else if items.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(48.0);
                        ui.label(
                            RichText::new(
                                "Nhập từ khóa hoặc chọn gợi ý phía trên để tìm nhãn dán Zalo.",
                            )
                            .size(12.5)
                            .color(pal.text_muted),
                        );
                    });
                } else {
                    self.render_sticker_items_grid_columns(
                        ui,
                        &items,
                        layout,
                        thread_id,
                        is_group,
                        pal,
                    );
                }
            }
            StickerTab::Popular | StickerTab::Onion => {
                let (title, presets) = if self.sticker_tab == StickerTab::Popular {
                    ("Phổ biến", POPULAR_STICKERS)
                } else {
                    ("Củ hành", ONION_STICKERS)
                };
                render_pack_subheader(ui, title, presets.len(), false, pal);
                ui.add_space(4.0);
                let items: Vec<crate::chat::StickerItem> = presets
                    .iter()
                    .map(|p| crate::chat::StickerItem {
                        sticker_id: p.sticker_id,
                        cate_id: p.cate_id,
                        sticker_type: p.sticker_type,
                        label: p.label.to_string(),
                    })
                    .collect();
                self.render_sticker_items_grid_columns(
                    ui,
                    &items,
                    layout,
                    thread_id,
                    is_group,
                    pal,
                );
            }
            StickerTab::Pack(cid) => {
                let pack_name = self
                    .pinned_sticker_packs
                    .iter()
                    .find(|(id, _)| *id == cid)
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| format!("Bộ #{cid}"));
                let is_builtin_pack = FEATURED_PACK_TABS.iter().any(|&(id, _)| id == cid);
                if let Some(items) = self.sticker_pack_items.get(&cid).cloned() {
                    if render_pack_subheader(ui, &pack_name, items.len(), !is_builtin_pack, pal) {
                        self.pinned_sticker_packs.retain(|(id, _)| *id != cid);
                        self.sticker_tab = StickerTab::Popular;
                        return;
                    }
                    ui.add_space(4.0);
                    self.render_sticker_items_grid_columns(
                        ui,
                        &items,
                        layout,
                        thread_id,
                        is_group,
                        pal,
                    );
                } else if self.loading_sticker_packs.contains(&cid) {
                    if render_pack_subheader(ui, &pack_name, 0, !is_builtin_pack, pal) {
                        self.pinned_sticker_packs.retain(|(id, _)| *id != cid);
                        self.sticker_tab = StickerTab::Popular;
                        return;
                    }
                    ui.vertical_centered(|ui| {
                        ui.add_space(48.0);
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Đang tải bộ nhãn dán từ máy chủ Zalo…")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    });
                } else {
                    if render_pack_subheader(ui, &pack_name, 0, !is_builtin_pack, pal) {
                        self.pinned_sticker_packs.retain(|(id, _)| *id != cid);
                        self.sticker_tab = StickerTab::Popular;
                        return;
                    }
                    ui.vertical_centered(|ui| {
                        ui.add_space(40.0);
                        ui.label(
                            RichText::new("Không tải được bộ nhãn dán này.")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("{} Thử tải lại", lucide::REFRESH))
                                        .size(12.0)
                                        .color(pal.text_primary),
                                )
                                .fill(pal.bg_input)
                                .stroke(Stroke::new(1.0_f32, pal.border))
                                .rounding(Rounding::same(8.0)),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.failed_sticker_packs.remove(&cid);
                            if self.loading_sticker_packs.insert(cid) {
                                if let Some(tx) = WORKER_TX.get() {
                                    let _ = tx.send(WorkerCmd::FetchStickerPack {
                                        cate_id: cid,
                                        name: pack_name,
                                    });
                                }
                            }
                        }
                    });
                }
            }
            StickerTab::Store | StickerTab::Emoji | StickerTab::Gif => {}
        }
    }

    fn render_sticker_store_panel(
        &mut self,
        ui: &mut egui::Ui,
        popover_w: f32,
        pal: &ThemePalette,
    ) {
        let search_outer_w = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let bar_w = (search_outer_w - 34.0).max(120.0);
            egui::Frame::none()
                .fill(pal.bg_input)
                .stroke(Stroke::new(1.0_f32, pal.border))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(9.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width((bar_w - 18.0).max(90.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                        draw_lucide_icon(
                            ui.painter(),
                            ic_r.center(),
                            lucide::SEARCH,
                            13.0,
                            pal.text_muted,
                        );
                        let has_q = !self.sticker_store_filter.is_empty();
                        let edit_w = (ui.available_width() - if has_q { 22.0 } else { 4.0 }).max(60.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.sticker_store_filter)
                                .frame(false)
                                .hint_text("Tìm trong kho nhãn dán Zalo (VD: Zapy, Mèo, Tết…)")
                                .text_color(pal.text_primary)
                                .font(FontId::proportional(12.5))
                                .desired_width(edit_w),
                        );
                        if has_q {
                            let (clr_r, clr_resp) =
                                ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                            if clr_resp.hovered() {
                                ui.painter().circle_filled(clr_r.center(), 8.0, pal.bg_hover);
                            }
                            draw_lucide_icon(
                                ui.painter(),
                                clr_r.center(),
                                lucide::X,
                                11.5,
                                pal.text_muted,
                            );
                            if clr_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.sticker_store_filter.clear();
                            }
                        }
                    });
                });

            let (ref_r, ref_resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
            ui.painter().rect_filled(
                ref_r,
                Rounding::same(8.0),
                if ref_resp.hovered() { pal.bg_hover } else { pal.bg_input },
            );
            ui.painter().rect_stroke(
                ref_r,
                Rounding::same(8.0),
                Stroke::new(1.0_f32, pal.border),
            );
            draw_lucide_icon(
                ui.painter(),
                ref_r.center(),
                lucide::REFRESH,
                13.5,
                if ref_resp.hovered() { pal.text_primary } else { pal.text_secondary },
            );
            if ref_resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Tải lại kho nhãn dán")
                .clicked()
            {
                self.sticker_store_loading = true;
                self.sticker_store_attempted = true;
                if let Some(tx) = WORKER_TX.get() {
                    let _ = tx.send(WorkerCmd::FetchStickerStore);
                }
            }
        });
        ui.add_space(8.0);

        if self.sticker_store_loading && self.sticker_store_packs.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.spinner();
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Đang tải danh mục Kho Nhãn Dán Zalo…")
                        .size(12.5)
                        .color(pal.text_muted),
                );
            });
            return;
        }
        if self.sticker_store_packs.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(
                    RichText::new("Không tải được danh mục Kho Nhãn Dán Zalo.")
                        .size(12.5)
                        .color(pal.text_muted),
                );
                ui.add_space(8.0);
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!("{} Thử tải lại kho", lucide::REFRESH))
                                .size(12.0)
                                .color(pal.text_primary),
                        )
                        .fill(pal.bg_input)
                        .stroke(Stroke::new(1.0_f32, pal.border))
                        .rounding(Rounding::same(8.0)),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked()
                {
                    self.sticker_store_loading = true;
                    if let Some(tx) = WORKER_TX.get() {
                        let _ = tx.send(WorkerCmd::FetchStickerStore);
                    }
                }
            });
            return;
        }

        let q = self.sticker_store_filter.trim().to_lowercase();
        let packs_snapshot: Vec<crate::chat::StickerPackInfo> = self
            .sticker_store_packs
            .iter()
            .filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q))
            .take(120)
            .cloned()
            .collect();

        if packs_snapshot.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(
                    RichText::new("Không tìm thấy bộ nhãn phù hợp.")
                        .size(12.5)
                        .color(pal.text_muted),
                );
            });
            return;
        }

        let inner_w = ui.available_width().max(200.0);
        let store_cols: usize = if popover_w >= 490.0 { 2 } else { 1 };
        let gap = 8.0_f32;
        let card_w = ((inner_w - gap * (store_cols.saturating_sub(1) as f32) - 8.0)
            / store_cols as f32)
            .max(160.0);

        let mut open_pack: Option<(u64, String)> = None;
        egui::ScrollArea::vertical()
            .id_salt("sticker_store_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for row in packs_snapshot.chunks(store_cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for pack in row {
                            let icon_key = format!("pack_ic_{}", pack.id);
                            if !pack.icon_url.is_empty() {
                                self.request_sticker_image(
                                    icon_key.clone(),
                                    pack.icon_url.clone(),
                                );
                            }
                            let is_pinned =
                                self.pinned_sticker_packs.iter().any(|(id, _)| *id == pack.id);

                            let (card_rect, card_resp) =
                                ui.allocate_exact_size(Vec2::new(card_w, 56.0), Sense::click());
                            let card_bg = if card_resp.hovered() {
                                pal.bg_hover
                            } else {
                                pal.bg_input
                            };
                            let card_border = if card_resp.hovered() {
                                pal.primary
                            } else {
                                pal.border
                            };
                            ui.painter().rect_filled(card_rect, Rounding::same(8.0), card_bg);
                            ui.painter().rect_stroke(
                                card_rect,
                                Rounding::same(8.0),
                                Stroke::new(1.0_f32, card_border),
                            );

                            let ic_rect = Rect::from_min_size(
                                Pos2::new(card_rect.left() + 8.0, card_rect.top() + 8.0),
                                Vec2::splat(40.0),
                            );
                            if let Some(tex) = self.sticker_textures.get(&icon_key) {
                                crate::gui::mark_texture_used(&icon_key);
                                paint_aspect_texture(ui.painter(), tex, ic_rect, 40.0);
                            } else {
                                ui.painter().rect_filled(
                                    ic_rect,
                                    Rounding::same(6.0),
                                    pal.bg_input_track,
                                );
                                draw_icon_sticker(
                                    ui.painter(),
                                    ic_rect.center(),
                                    16.0,
                                    pal.text_muted,
                                );
                            }

                            let text_x = card_rect.left() + 56.0;
                            let max_chars = ((card_w - 118.0) / 7.2).round().max(12.0) as usize;
                            ui.painter().text(
                                Pos2::new(text_x, card_rect.top() + 19.0),
                                egui::Align2::LEFT_CENTER,
                                truncate_chars(&pack.name, max_chars),
                                FontId::proportional(12.5),
                                pal.text_primary,
                            );
                            ui.painter().text(
                                Pos2::new(text_x, card_rect.top() + 38.0),
                                egui::Align2::LEFT_CENTER,
                                format!("{} nhãn dán", pack.total_image),
                                FontId::proportional(11.0),
                                pal.text_muted,
                            );

                            let action_lbl = if is_pinned { "Mở" } else { "+ Thêm" };
                            let action_col = if is_pinned { pal.text_secondary } else { pal.primary };
                            ui.painter().text(
                                Pos2::new(card_rect.right() - 10.0, card_rect.center().y),
                                egui::Align2::RIGHT_CENTER,
                                action_lbl,
                                FontId::proportional(11.5),
                                action_col,
                            );

                            if card_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(&pack.name)
                                .clicked()
                            {
                                open_pack = Some((pack.id, pack.name.clone()));
                            }
                        }
                    });
                }
            });

        if let Some((cid, pname)) = open_pack {
            if !self.pinned_sticker_packs.iter().any(|(id, _)| *id == cid) {
                self.pinned_sticker_packs.insert(0, (cid, pname.clone()));
            }
            self.sticker_tab = StickerTab::Pack(cid);
            if !self.sticker_pack_items.contains_key(&cid)
                && !self.failed_sticker_packs.contains(&cid)
                && self.loading_sticker_packs.insert(cid)
            {
                if let Some(tx) = WORKER_TX.get() {
                    let _ = tx.send(WorkerCmd::FetchStickerPack {
                        cate_id: cid,
                        name: pname,
                    });
                }
            }
        }
    }

    fn render_emoji_tab_panel(
        &mut self,
        ui: &mut egui::Ui,
        popover_w: f32,
        pal: &ThemePalette,
    ) {
        let active_cat = self
            .sticker_emoji_category
            .min(EMOJI_CATEGORIES.len().saturating_sub(1));

        let filter_w = (ui.available_width() - 140.0).clamp(130.0, 340.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Tìm biểu cảm:")
                    .size(12.0)
                    .color(pal.text_secondary),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.emoji_picker_filter)
                    .hint_text("VD: cười, yêu, khóc, ngủ…")
                    .desired_width(filter_w),
            );
            if !self.emoji_picker_filter.is_empty() && ui.small_button("Xóa").clicked() {
                self.emoji_picker_filter.clear();
            }
        });
        ui.add_space(4.0);

        let query_folded = fold_vn_search(self.emoji_picker_filter.trim());
        let filtering = !query_folded.is_empty();
        if !filtering {
            egui::ScrollArea::horizontal()
                .id_salt("sticker_emoji_cat_scroll")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        for (idx, &(cat_name, _)) in EMOJI_CATEGORIES.iter().enumerate() {
                            let is_sel = idx == active_cat;
                            let btn = egui::Button::new(
                                RichText::new(cat_name)
                                    .size(11.5)
                                    .color(if is_sel { pal.primary } else { pal.text_secondary })
                                    .strong(),
                            )
                            .fill(if is_sel { pal.bg_selected } else { pal.bg_input_track })
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::same(8.0))
                            .min_size(Vec2::new(0.0, 26.0));
                            if ui
                                .add(btn)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.sticker_emoji_category = idx;
                            }
                        }
                    });
                });
            ui.add_space(6.0);
        }
        let visible: Vec<&'static str> = if filtering {
            filtered_picker_emoji(&self.emoji_picker_filter)
        } else {
            EMOJI_CATEGORIES[active_cat].1.to_vec()
        };
        let inner_w = ui.available_width().max(180.0);
        let cols: usize = if popover_w >= 490.0 {
            10
        } else if popover_w >= 330.0 {
            8
        } else {
            6
        };
        let gap = 4.0_f32;
        let cell_side =
            ((inner_w - gap * (cols.saturating_sub(1) as f32) - 8.0) / cols as f32)
                .clamp(32.0, 44.0);

        let mut picked_emoji: Option<&'static str> = None;
        egui::ScrollArea::vertical()
            .id_salt(("sticker_emoji_grid", active_cat, filtering))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = gap;
                if visible.is_empty() {
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new("Không tìm thấy biểu cảm phù hợp.")
                            .size(12.5)
                            .color(pal.text_muted),
                    );
                }
                for row in visible.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &emoji in row {
                            let (rect, resp) =
                                ui.allocate_exact_size(Vec2::splat(cell_side), Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(rect, Rounding::same(8.0), pal.bg_hover);
                            }
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                emoji,
                                FontId::proportional(if resp.hovered() { 23.0 } else { 21.0 }),
                                pal.text_primary,
                            );
                            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                picked_emoji = Some(emoji);
                            }
                        }
                    });
                }
            });

        if let Some(emoji) = picked_emoji {
            self.pending_emoji_insert = Some(emoji.to_string());
        }
    }

    fn render_sticker_bottom_dock(
        &mut self,
        ui: &mut egui::Ui,
        popover_w: f32,
        pal: &ThemePalette,
    ) {
        ui.painter().hline(
            ui.max_rect().left()..=ui.max_rect().right(),
            ui.cursor().top(),
            Stroke::new(1.0_f32, pal.border),
        );

        egui::Frame::none()
            .fill(pal.bg_sidebar)
            .rounding(Rounding {
                nw: 0.0,
                ne: 0.0,
                sw: 12.0,
                se: 12.0,
            })
            .inner_margin(Margin::symmetric(10.0, 5.0))
            .show(ui, |ui| {
                ui.set_width((popover_w - 20.0).max(160.0));
                ui.set_height(34.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let pop_active = self.sticker_tab == StickerTab::Popular;
                    let (pop_r, pop_resp) =
                        ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                    if pop_active {
                        ui.painter().rect_filled(pop_r, Rounding::same(8.0), pal.bg_selected);
                        ui.painter().rect_stroke(
                            pop_r,
                            Rounding::same(8.0),
                            Stroke::new(1.5_f32, pal.primary),
                        );
                    } else if pop_resp.hovered() {
                        ui.painter().rect_filled(pop_r, Rounding::same(8.0), pal.bg_hover);
                    }
                    draw_lucide_icon(
                        ui.painter(),
                        pop_r.center(),
                        lucide::FLAME,
                        16.0,
                        if pop_active { pal.primary } else { pal.text_secondary },
                    );
                    if pop_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Nhãn dán phổ biến")
                        .clicked()
                    {
                        self.sticker_tab = StickerTab::Popular;
                    }

                    let (left_r, left_resp) =
                        ui.allocate_exact_size(Vec2::new(20.0, 34.0), Sense::click());
                    if left_resp.hovered() {
                        ui.painter().rect_filled(left_r, Rounding::same(6.0), pal.bg_hover);
                    }
                    draw_lucide_icon(
                        ui.painter(),
                        left_r.center(),
                        lucide::CHEVRON_LEFT,
                        14.0,
                        if left_resp.hovered() { pal.text_primary } else { pal.text_muted },
                    );
                    if left_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Cuộn bộ nhãn sang trái")
                        .clicked()
                    {
                        self.sticker_dock_scroll_delta = 140.0;
                    }

                    let scroll_w = (ui.available_width() - 62.0).max(60.0);
                    let pending_dock_delta = std::mem::take(&mut self.sticker_dock_scroll_delta);
                    let pinned_snapshot = self.pinned_sticker_packs.clone();
                    let wheel_y = ui.input(|i| i.smooth_scroll_delta.y);

                    egui::ScrollArea::horizontal()
                        .id_salt("sticker_bottom_dock_scroll")
                        .max_width(scroll_w)
                        .max_height(34.0)
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        )
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if pending_dock_delta.abs() > 0.1 {
                                ui.scroll_with_delta(Vec2::new(pending_dock_delta, 0.0));
                            } else if wheel_y.abs() > 0.1
                                && ui.rect_contains_pointer(ui.max_rect())
                            {
                                ui.scroll_with_delta(Vec2::new(wheel_y, 0.0));
                            }

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;

                                let onion_active = self.sticker_tab == StickerTab::Onion;
                                let onion_key = "stk_0_1".to_string();
                                self.request_sticker_image(onion_key.clone(), sticker_thumb_url(0, 1));
                                let (on_r, on_resp) =
                                    ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                                paint_dock_pack_tile(
                                    ui.painter(),
                                    on_r,
                                    onion_active,
                                    on_resp.hovered(),
                                    self.sticker_textures.get(&onion_key),
                                    pal,
                                );
                                if self.sticker_textures.contains_key(&onion_key) {
                                    crate::gui::mark_texture_used(&onion_key);
                                }
                                if on_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Củ hành (30)")
                                    .clicked()
                                {
                                    self.sticker_tab = StickerTab::Onion;
                                }

                                for (cid, pname) in pinned_snapshot {
                                    let tab = StickerTab::Pack(cid);
                                    let active = self.sticker_tab == tab;
                                    let (thumb_key, thumb_url) = self.resolve_pack_thumb(cid);
                                    if let (Some(k), Some(u)) = (thumb_key.clone(), thumb_url) {
                                        self.request_sticker_image(k, u);
                                    }
                                    let tex = thumb_key
                                        .as_deref()
                                        .and_then(|k| self.sticker_textures.get(k));
                                    if let Some(k) = thumb_key.as_deref() {
                                        if tex.is_some() {
                                            crate::gui::mark_texture_used(k);
                                        }
                                    }

                                    let (p_r, p_resp) =
                                        ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                                    paint_dock_pack_tile(
                                        ui.painter(),
                                        p_r,
                                        active,
                                        p_resp.hovered(),
                                        tex,
                                        pal,
                                    );
                                    if p_resp
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(&pname)
                                        .clicked()
                                    {
                                        self.sticker_tab = tab;
                                        if !self.sticker_pack_items.contains_key(&cid)
                                            && !self.failed_sticker_packs.contains(&cid)
                                            && self.loading_sticker_packs.insert(cid)
                                        {
                                            if let Some(tx) = WORKER_TX.get() {
                                                let _ = tx.send(WorkerCmd::FetchStickerPack {
                                                    cate_id: cid,
                                                    name: pname,
                                                });
                                            }
                                        }
                                    }
                                }
                            });
                        });

                    let (right_r, right_resp) =
                        ui.allocate_exact_size(Vec2::new(20.0, 34.0), Sense::click());
                    if right_resp.hovered() {
                        ui.painter().rect_filled(right_r, Rounding::same(6.0), pal.bg_hover);
                    }
                    draw_lucide_icon(
                        ui.painter(),
                        right_r.center(),
                        lucide::CHEVRON_RIGHT,
                        14.0,
                        if right_resp.hovered() { pal.text_primary } else { pal.text_muted },
                    );
                    if right_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Cuộn bộ nhãn sang phải")
                        .clicked()
                    {
                        self.sticker_dock_scroll_delta = -140.0;
                    }

                    let store_active = self.sticker_tab == StickerTab::Store;
                    let (add_r, add_resp) =
                        ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
                    if store_active || add_resp.hovered() {
                        ui.painter().rect_filled(
                            add_r,
                            Rounding::same(8.0),
                            if store_active { pal.bg_selected } else { pal.bg_hover },
                        );
                    }
                    draw_lucide_icon(
                        ui.painter(),
                        add_r.center(),
                        lucide::PLUS,
                        16.0,
                        if store_active { pal.primary } else { pal.text_secondary },
                    );
                    if add_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Mở Kho Nhãn Dán Zalo")
                        .clicked()
                    {
                        self.sticker_tab = StickerTab::Store;
                    }
                });
            });
    }

    fn resolve_pack_thumb(&self, cate_id: u64) -> (Option<String>, Option<String>) {
        if let Some(pack) = self.sticker_store_packs.iter().find(|p| p.id == cate_id) {
            if !pack.icon_url.is_empty() {
                return (Some(format!("pack_ic_{cate_id}")), Some(pack.icon_url.clone()));
            }
        }
        if let Some(first) = self
            .sticker_pack_items
            .get(&cate_id)
            .and_then(|items| items.first())
        {
            let key = format!("stk_{}_{}", first.cate_id, first.sticker_id);
            let url = sticker_thumb_url(first.cate_id, first.sticker_id);
            return (Some(key), Some(url));
        }
        (None, None)
    }

    fn render_sticker_items_grid_columns(
        &mut self,
        ui: &mut egui::Ui,
        items: &[crate::chat::StickerItem],
        layout: &StickerPopoverLayout,
        thread_id: &str,
        is_group: bool,
        pal: &ThemePalette,
    ) {
        let cols = layout.cols.max(1);
        let cell_size = layout.cell_size;
        let gap = layout.grid_gap;
        let mut send_choice: Option<crate::chat::StickerItem> = None;

        egui::ScrollArea::vertical()
            .id_salt(("sticker_items_grid", self.sticker_tab_salt()))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = gap;
                for row in items.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for item in row {
                            let key = format!("stk_{}_{}", item.cate_id, item.sticker_id);
                            let url = sticker_thumb_url(item.cate_id, item.sticker_id);
                            self.request_sticker_image(key.clone(), url);

                            let (cell_rect, cell_resp) =
                                ui.allocate_exact_size(Vec2::splat(cell_size), Sense::click());
                            if cell_resp.hovered() {
                                ui.painter().rect_filled(
                                    cell_rect,
                                    Rounding::same(8.0),
                                    pal.bg_hover,
                                );
                            }

                            if let Some(tex) = self.sticker_textures.get(&key) {
                                crate::gui::mark_texture_used(&key);
                                let max_side =
                                    (cell_size - if cell_resp.hovered() { 4.0 } else { 8.0 })
                                        .max(24.0);
                                paint_aspect_texture(ui.painter(), tex, cell_rect, max_side);
                            } else {
                                ui.painter().rect_filled(
                                    cell_rect.shrink(8.0),
                                    Rounding::same(8.0),
                                    pal.bg_input_track,
                                );
                            }

                            if cell_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(&item.label)
                                .clicked()
                            {
                                send_choice = Some(item.clone());
                            }
                        }
                    });
                }
            });

        if let Some(item) = send_choice {
            self.sticker_picker_open = false;
            self.composer_focus_pending = true;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SendSticker {
                    to_id: thread_id.to_string(),
                    sticker_id: item.sticker_id,
                    cate_id: item.cate_id,
                    sticker_type: item.sticker_type,
                    is_group,
                });
            }
        }
    }

    /// Resolve contextual sticker suggestions for the current `self.input_message` (matching Zalo Web App's
    /// live auto-call sticker suggestion bar above the composer when typing keywords, phrases, or emoticons).
    pub(super) fn resolve_contextual_sticker_suggestions(
        &mut self,
        ctx: &egui::Context,
    ) -> Vec<crate::chat::StickerItem> {
        if !self.settings.suggest_stickers_while_typing
            || !self.settings.enable_sticker_keyword_search
        {
            self.composer_sticker_selected = None;
            return Vec::new();
        }
        if self.input_message != self.last_composer_text {
            self.last_composer_text = self.input_message.clone();
            self.last_composer_edit_at = std::time::Instant::now();
            self.composer_sticker_selected = None;
        }

        let trimmed = self.input_message.trim();
        if trimmed.is_empty() {
            self.dismissed_sticker_suggest_for.clear();
            self.composer_sticker_selected = None;
            return Vec::new();
        }
        if trimmed.contains('\n')
            || trimmed.starts_with('#')
            || trimmed.starts_with('@')
            || trimmed.starts_with('/')
            || trimmed.split_whitespace().count() > 5
            || trimmed.chars().count() > 36
        {
            self.composer_sticker_selected = None;
            return Vec::new();
        }
        if self.dismissed_sticker_suggest_for == trimmed {
            return Vec::new();
        }

        let has_alpha = trimmed.chars().any(|c| c.is_alphabetic());
        let low = crate::chat::normalize_sticker_keyword(trimmed);
        let folded = fold_vn_search(&low);
        let instant_match = instant_contextual_stickers(trimmed);
        let word_count = low.split_whitespace().count();
        let char_count = low.chars().count();
        let digit_count = low.chars().filter(|c| c.is_ascii_digit()).count();
        let is_url_like = low.contains("://")
            || low.starts_with("www.")
            || low.contains(".com")
            || low.contains(".vn")
            || low.contains(".net");

        let query_kw = if !has_alpha {
            // Pure emoji / emoticon (`:)`, `🙂`, `😂`, `....`, `???`) -> map to canonical emotion keyword
            instant_match
                .as_ref()
                .map(|(api_kw, _)| (*api_kw).to_string())
        } else if !is_url_like
            && digit_count <= 2
            && (1..=5).contains(&word_count)
            && (2..=32).contains(&char_count)
        {
            // Alphabetic Vietnamese/English chat input: query the exact normalized phrase
            // so Zalo's live `/suggest/stickers` + `/search` APIs return specific stickers
            // for `"khóc"`, `"nhớ"`, `"cố lên"`, `"mệt quá"`, `"đi chơi"`, `"trà sữa"`, etc.
            Some(low.clone())
        } else if let Some((api_kw, _)) = &instant_match {
            Some((*api_kw).to_string())
        } else if self.sticker_suggest_keywords.contains(&low) {
            Some(low.clone())
        } else if !folded.is_empty() && self.sticker_suggest_keywords.contains(&folded) {
            Some(folded)
        } else {
            None
        };

        let Some(kw) = query_kw else {
            self.composer_sticker_selected = None;
            return Vec::new();
        };

        // Debounce alphabetic typing by 145ms before firing network requests so Vietnamese
        // Telex/VNI composition (`b-u-o-o-n-f` -> `"buồn"`) completes cleanly without API spam,
        // while already-cached keywords and pure emojis/emoticons render at 0ms.
        let already_cached = self.composer_sticker_cache.contains_key(&kw);
        if has_alpha && !already_cached {
            let elapsed = self.last_composer_edit_at.elapsed();
            let debounce = Duration::from_millis(145);
            if elapsed < debounce {
                ctx.request_repaint_after(debounce - elapsed + Duration::from_millis(8));
                return Vec::new();
            }
        }

        if !already_cached && self.composer_sticker_loading.insert(kw.clone()) {
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SuggestComposerStickers {
                    keyword: kw.clone(),
                });
            }
        }

        const EXCLUDED_PACKS: &[u64] = &[
            0, 50, 10788, 11190, 11984, 11998, 12002, 12003, 12024, 12658,
        ];
        let mut out: Vec<crate::chat::StickerItem> = Vec::new();
        let mut seen = HashSet::new();

        // Prioritize live Zalo API stickers first once loaded; use curated presets as instant 0ms
        // fallback while the live query is in flight or to top up sparse results.
        if let Some(api_items) = self.composer_sticker_cache.get(&kw) {
            for it in api_items.iter().take(18) {
                if !EXCLUDED_PACKS.contains(&it.cate_id) && seen.insert(it.sticker_id) {
                    out.push(it.clone());
                }
            }
        }
        if let Some((_, preset_items)) = instant_match {
            for it in preset_items {
                if !EXCLUDED_PACKS.contains(&it.cate_id) && seen.insert(it.sticker_id) {
                    out.push(it);
                }
            }
        }
        out.truncate(16);
        out
    }

    /// Render the floating contextual sticker suggestion popover (`egui::Area`) anchored directly
    /// above `composer_rect` (matching Zalo PC's `PopoverIdentitiesDefine.STICKER_SUGGESTION`).
    pub(super) fn render_contextual_sticker_popover(
        &mut self,
        ctx: &egui::Context,
        composer_rect: Rect,
        items: &[crate::chat::StickerItem],
        thread_id: &str,
        is_group: bool,
        pal: &ThemePalette,
    ) {
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.dismissed_sticker_suggest_for = self.input_message.trim().to_string();
            self.composer_sticker_selected = None;
            self.composer_focus_pending = true;
            return;
        }

        let strip_h = 80.0_f32;
        let strip_w = composer_rect.width().max(200.0);
        let pos = Pos2::new(composer_rect.left(), (composer_rect.top() - strip_h - 6.0).max(48.0));

        let mut send_item: Option<crate::chat::StickerItem> = None;
        let mut dismiss_clicked = false;
        let mut open_search_clicked = false;
        let is_loading_live = !self.composer_sticker_loading.is_empty();
        let selected_idx = self.composer_sticker_selected;

        egui::Area::new(Id::new("zalo_contextual_sticker_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(pal.bg_elevated)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .rounding(Rounding::same(12.0))
                    .shadow(egui::epaint::Shadow {
                        offset: Vec2::new(0.0, 4.0),
                        blur: 14.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(if pal.is_dark { 100 } else { 32 }),
                    })
                    .inner_margin(Margin::symmetric(14.0, 7.0))
                    .show(ui, |ui| {
                        let inner_w = (strip_w - 28.0).max(160.0);
                        ui.set_width(inner_w);
                        ui.set_max_height(64.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Gợi ý").size(11.5).color(pal.text_muted));
                            ui.add_space(6.0);
                            let scroll_w = (inner_w - 108.0).max(100.0);
                            let wheel_y = ui.input(|i| i.smooth_scroll_delta.y);
                            egui::ScrollArea::horizontal()
                                .id_salt("contextual_sticker_suggest_scroll")
                                .max_width(scroll_w)
                                .max_height(64.0)
                                .scroll_bar_visibility(
                                    egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    if wheel_y.abs() > 0.1
                                        && ui.rect_contains_pointer(ui.max_rect())
                                    {
                                        ui.scroll_with_delta(Vec2::new(wheel_y, 0.0));
                                    }
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        for (idx, item) in items.iter().enumerate() {
                                            let key = format!(
                                                "stk_{}_{}",
                                                item.cate_id, item.sticker_id
                                            );
                                            let url =
                                                sticker_thumb_url(item.cate_id, item.sticker_id);

                                            self.request_sticker_image(key.clone(), url);

                                            let (cell_rect, cell_resp) = ui.allocate_exact_size(
                                                Vec2::new(62.0, 62.0),
                                                Sense::click(),
                                            );
                                            let hovered = cell_resp.hovered();
                                            let is_kb_sel = selected_idx == Some(idx);
                                            if hovered || is_kb_sel {
                                                ui.painter().rect_filled(
                                                    cell_rect,
                                                    Rounding::same(10.0),
                                                    if is_kb_sel {
                                                        pal.primary.linear_multiply(0.18)
                                                    } else {
                                                        pal.bg_hover
                                                    },
                                                );
                                                ui.painter().rect_stroke(
                                                    cell_rect,
                                                    Rounding::same(10.0),
                                                    Stroke::new(1.3_f32, pal.primary),
                                                );
                                            }

                                            if let Some(tex) = self.sticker_textures.get(&key) {
                                                let [tw, th] = tex.size();
                                                let tw_f = (tw.max(1)) as f32;
                                                let th_f = (th.max(1)) as f32;
                                                let box_side = if hovered || is_kb_sel {
                                                    58.0_f32
                                                } else {
                                                    54.0_f32
                                                };
                                                let scale =
                                                    (box_side / tw_f).min(box_side / th_f);
                                                let draw_size =
                                                    Vec2::new(tw_f * scale, th_f * scale);
                                                let img_rect = Rect::from_center_size(
                                                    cell_rect.center(),
                                                    draw_size,
                                                );
                                                ui.painter().image(
                                                    tex.id(),
                                                    img_rect,
                                                    Rect::from_min_max(
                                                        Pos2::ZERO,
                                                        Pos2::new(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            } else {
                                                ui.painter().rect_filled(
                                                    cell_rect.shrink(6.0),
                                                    Rounding::same(8.0),
                                                    pal.bg_elevated,
                                                );
                                                ui.painter().text(
                                                    cell_rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    truncate_chars(&item.label, 8),
                                                    FontId::proportional(9.5),
                                                    pal.text_muted,
                                                );
                                            }

                                            if cell_resp
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .on_hover_text(
                                                    "Bấm để gửi nhãn dán (hoặc dùng phím ↑ ← → Enter)",
                                                )
                                                .clicked()
                                            {
                                                send_item = Some(item.clone());
                                            }
                                        }
                                    });
                                });

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (close_slot, close_resp) =
                                    ui.allocate_exact_size(Vec2::new(26.0, 62.0), Sense::click());
                                let close_center = close_slot.center();
                                if close_resp.hovered() {
                                    ui.painter()
                                        .circle_filled(close_center, 12.0, pal.bg_hover);
                                }
                                draw_lucide_icon(
                                    ui.painter(),
                                    close_center,
                                    lucide::X,
                                    13.5,
                                    if close_resp.hovered() {
                                        pal.text_primary
                                    } else {
                                        pal.text_muted
                                    },
                                );
                                if close_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Ẩn thanh gợi ý nhãn dán (Esc)")
                                    .clicked()
                                {
                                    dismiss_clicked = true;
                                }

                                let (more_slot, more_resp) =
                                    ui.allocate_exact_size(Vec2::new(26.0, 62.0), Sense::click());
                                let more_center = more_slot.center();
                                if more_resp.hovered() {
                                    ui.painter()
                                        .circle_filled(more_center, 12.0, pal.bg_hover);
                                }
                                if is_loading_live {
                                    ui.put(
                                        Rect::from_center_size(more_center, Vec2::new(14.0, 14.0)),
                                        egui::Spinner::new().size(13.0).color(pal.primary),
                                    );
                                } else {
                                    draw_lucide_icon(
                                        ui.painter(),
                                        more_center,
                                        lucide::SEARCH,
                                        13.0,
                                        if more_resp.hovered() {
                                            pal.primary
                                        } else {
                                            pal.text_muted
                                        },
                                    );
                                }
                                if more_resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Xem thêm nhãn dán cho từ khóa này")
                                    .clicked()
                                {
                                    open_search_clicked = true;
                                }
                            });
                        });
                    });
            });

        if open_search_clicked {
            let q = crate::chat::normalize_sticker_keyword(self.input_message.trim());
            if !q.is_empty() {
                self.sticker_picker_open = true;
                self.sticker_tab = StickerTab::Search;
                self.sticker_search_query = q.clone();
                self.last_sticker_search_dispatched = q.clone();
                self.sticker_search_loading = true;
                if let Some(tx) = WORKER_TX.get() {
                    let _ = tx.send(WorkerCmd::SearchStickers { keyword: q });
                }
            }
        }
        if dismiss_clicked {
            self.dismissed_sticker_suggest_for = self.input_message.trim().to_string();
            self.composer_sticker_selected = None;
            self.composer_focus_pending = true;
        }
        if let Some(chosen) = send_item {
            if !(self.remote && !super::ipc_client::is_connected()) {
                self.input_message.clear();
                self.dismissed_sticker_suggest_for.clear();
                self.composer_sticker_selected = None;
                self.composer_focus_pending = true;
                if let Some(tx) = WORKER_TX.get() {
                    let _ = tx.send(WorkerCmd::SendSticker {
                        to_id: thread_id.to_string(),
                        sticker_id: chosen.sticker_id,
                        cate_id: chosen.cate_id,
                        sticker_type: chosen.sticker_type,
                        is_group,
                    });
                }
            }
        }
    }


    /// Preview-thumb grid for one GIF section; returns the clicked item.
    fn render_gif_grid(
        &mut self,
        ui: &mut egui::Ui,
        items: &[crate::chat::GifItem],
        pal: &ThemePalette,
    ) -> Option<crate::chat::GifItem> {
        let mut chosen = None;
        let avail_w = ui.available_width().max(160.0);
        let cols = ((avail_w / 88.0).floor() as usize).clamp(2, 6);
        let gap = 8.0_f32;
        let cell_size = (((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).clamp(52.0, 84.0))
            .min(avail_w);
        for row in items.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for item in row {
                    let url = item
                        .preview_url
                        .as_deref()
                        .filter(|u| !u.trim().is_empty())
                        .unwrap_or(&item.thumb);
                    let key = format!("gifprev_{}", crate::crypto::md5_hex(url));
                    self.request_sticker_image(key.clone(), url.to_string());
                    let (cell_rect, cell_resp) =
                        ui.allocate_exact_size(Vec2::splat(cell_size), Sense::click());
                    if cell_resp.hovered() {
                        ui.painter()
                            .rect_filled(cell_rect, Rounding::same(8.0), pal.bg_hover);
                    }
                    if let Some(tex) = self.sticker_textures.get(&key) {
                        crate::gui::mark_texture_used(&key);
                        let max_side =
                            (cell_size - if cell_resp.hovered() { 4.0 } else { 8.0 }).max(24.0);
                        paint_aspect_texture(ui.painter(), tex, cell_rect, max_side);
                    } else {
                        ui.painter().rect_filled(
                            cell_rect.shrink(8.0),
                            Rounding::same(8.0),
                            pal.bg_input_track,
                        );
                    }
                    if cell_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Bấm để gửi GIF")
                        .clicked()
                    {
                        chosen = Some(item.clone());
                    }
                }
            });
            ui.add_space(gap);
        }
        chosen
    }

    /// GIF tab body: keyword search (debounced at 2+ characters), local
    /// recents, then trending, each as a preview-thumb grid.
    fn render_gif_tab_panel(
        &mut self,
        ui: &mut egui::Ui,
        thread_id: &str,
        is_group: bool,
        pal: &ThemePalette,
    ) {
        if !self.gif_trending_attempted && !self.gif_trending_loading {
            self.gif_trending_attempted = true;
            self.gif_trending_loading = true;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::FetchGifTrending { offset: 0 });
            }
        }

        let mut trigger_kw: Option<String> = None;
        let search_outer_w = ui.available_width();
        egui::Frame::none()
            .fill(pal.bg_input)
            .stroke(Stroke::new(1.0_f32, pal.border))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.set_width((search_outer_w - 18.0).max(120.0));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                    draw_lucide_icon(ui.painter(), ic_r.center(), lucide::SEARCH, 13.0, pal.text_muted);
                    let edit_w = (ui.available_width() - 4.0).max(80.0);
                    let te = egui::TextEdit::singleline(&mut self.gif_search_query)
                        .frame(false)
                        .hint_text("Tìm GIF")
                        .text_color(pal.text_primary)
                        .font(FontId::proportional(12.5))
                        .desired_width(edit_w);
                    let resp = ui.add(te);
                    if resp.changed() {
                        self.last_gif_search_edit_at = std::time::Instant::now();
                        if self.gif_search_query.trim().is_empty() {
                            self.gif_search_results.clear();
                            self.last_gif_search_dispatched.clear();
                            self.gif_search_loading = false;
                            self.gif_search_offset = 0;
                        }
                    }
                    let enter = (resp.lost_focus() || resp.has_focus())
                        && ui.input(|i| i.key_pressed(Key::Enter));
                    if enter && self.gif_search_query.trim().chars().count() >= 2 {
                        trigger_kw = Some(self.gif_search_query.trim().to_string());
                    }
                });
            });

        let q_trimmed = self.gif_search_query.trim().to_string();
        let searching = q_trimmed.chars().count() >= 2;
        if searching && trigger_kw.is_none() && q_trimmed != self.last_gif_search_dispatched {
            let elapsed = self.last_gif_search_edit_at.elapsed();
            let debounce = Duration::from_millis(200);
            if elapsed >= debounce {
                trigger_kw = Some(q_trimmed.clone());
            } else {
                ui.ctx()
                    .request_repaint_after(debounce - elapsed + Duration::from_millis(10));
            }
        }
        if let Some(kw) = trigger_kw {
            self.last_gif_search_dispatched = kw.clone();
            self.gif_search_results.clear();
            self.gif_search_offset = 0;
            self.gif_search_loading = true;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SearchGifs {
                    keyword: kw,
                    offset: 0,
                });
            }
        }

        ui.add_space(6.0);
        let mut chosen: Option<crate::chat::GifItem> = None;
        let mut load_more_search = false;
        let mut load_more_trending = false;
        egui::ScrollArea::vertical()
            .id_salt("gif_picker_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width((search_outer_w - 4.0).max(140.0));
                if searching {
                    if self.gif_search_loading && self.gif_search_results.is_empty() {
                        ui.label(
                            RichText::new("Đang tìm GIF…")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    } else if self.gif_search_results.is_empty() {
                        ui.label(
                            RichText::new("Không tìm thấy GIF nào")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    } else {
                        let items = self.gif_search_results.clone();
                        if let Some(item) = self.render_gif_grid(ui, &items, pal) {
                            chosen = Some(item);
                        }
                        if !self.gif_search_loading && !self.gif_search_results.is_empty() {
                            ui.add_space(4.0);
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Tải thêm").size(12.0).color(pal.text_primary),
                                    )
                                    .fill(pal.bg_input_track)
                                    .stroke(Stroke::NONE)
                                    .rounding(Rounding::same(8.0)),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                load_more_search = true;
                            }
                        }
                    }
                } else {
                    let recents: Vec<crate::chat::GifItem> = self
                        .settings
                        .gif_recents
                        .iter()
                        .map(|entry| entry.gif.clone())
                        .collect();
                    if !recents.is_empty() {
                        ui.label(
                            RichText::new("Gần đây").size(12.5).color(pal.text_secondary).strong(),
                        );
                        ui.add_space(4.0);
                        if let Some(item) = self.render_gif_grid(ui, &recents, pal) {
                            chosen = Some(item);
                        }
                        ui.add_space(8.0);
                    }
                    ui.label(
                        RichText::new("Thịnh hành").size(12.5).color(pal.text_secondary).strong(),
                    );
                    ui.add_space(4.0);
                    if self.gif_trending_loading && self.gif_trending.is_empty() {
                        ui.label(
                            RichText::new("Đang tải GIF thịnh hành…")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    } else if self.gif_trending.is_empty() {
                        ui.label(
                            RichText::new("Chưa tải được GIF thịnh hành")
                                .size(12.5)
                                .color(pal.text_muted),
                        );
                    } else {
                        let items = self.gif_trending.clone();
                        if let Some(item) = self.render_gif_grid(ui, &items, pal) {
                            chosen = Some(item);
                        }
                        if !self.gif_trending_loading && !self.gif_trending.is_empty() {
                            ui.add_space(4.0);
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Tải thêm").size(12.0).color(pal.text_primary),
                                    )
                                    .fill(pal.bg_input_track)
                                    .stroke(Stroke::NONE)
                                    .rounding(Rounding::same(8.0)),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                load_more_trending = true;
                            }
                        }
                    }
                }
            });

        if load_more_search && !self.gif_search_loading {
            self.gif_search_loading = true;
            let offset = self.gif_search_offset;
            let keyword = self.last_gif_search_dispatched.clone();
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SearchGifs { keyword, offset });
            }
        }
        if load_more_trending && !self.gif_trending_loading {
            self.gif_trending_loading = true;
            let offset = self.gif_trending_offset;
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::FetchGifTrending { offset });
            }
        }

        if let Some(gif) = chosen {
            touch_gif_recent(&mut self.settings.gif_recents, &gif);
            self.settings.save();
            self.sticker_picker_open = false;
            self.composer_focus_pending = true;
            let client_id = crate::chat::next_client_message_id();
            crate::chat::reserve_send_client_id(
                thread_id,
                &crate::chat::send_reservation_key_gif(&gif.id, &gif.href),
                client_id,
            );
            let (ts, time) = (
                (crate::login::unix_now() * 1000) as i64,
                crate::ui::clock(),
            );
            if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                t.preview = "[GIF]".into();
                t.time = time.clone();
                let pos = t.messages.partition_point(|m| m.ts <= ts);
                t.messages.insert(
                    pos,
                    crate::chat::ChatMessage {
                        id: format!("out_{client_id}"),
                        client_message_id: client_id.to_string(),
                        kind: crate::message_model::MessageKind::Gif,
                        sender: "Tôi".into(),
                        text: "[GIF]".into(),
                        time,
                        is_outgoing: true,
                        ts,
                        delivery: crate::message_model::DeliveryState::Pending,
                        link_url: Some(gif.href.clone()),
                        link_thumb: Some(if gif.thumb.is_empty() {
                            gif.href.clone()
                        } else {
                            gif.thumb.clone()
                        }),
                        media_size: (gif.width > 0 && gif.height > 0)
                            .then_some([gif.width, gif.height]),
                        ..Default::default()
                    },
                );
            }
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SendGif {
                    to_id: thread_id.to_string(),
                    gif: gif.clone(),
                    is_group,
                    client_message_id: client_id.to_string(),
                });
            }
        }
    }

    pub(super) fn sticker_tab_salt(&self) -> u64 {
        match self.sticker_tab {
            StickerTab::Popular => 1,
            StickerTab::Emoji => 5,
            StickerTab::Onion => 2,
            StickerTab::Search => 3,
            StickerTab::Store => 4,
            StickerTab::Gif => 6,
            StickerTab::Pack(cid) => 1000 + cid,
        }
    }
}

/// Rank one used GIF into the persisted recents list.
///
/// Every existing point is halved; a reused GIF (matched by
/// [`gif_identity_key`]) gains 100 and refreshes its stored item, a new GIF
/// enters unshifted at 100; the list is then sorted by point descending
/// (stable, so ties keep their previous order) and capped at 32 entries.
///
/// Divergence from the official client: its `getRecentGifs` endpoint returns
/// an empty list in practice, so this app seeds the "Gần đây" section from
/// the locally persisted ranking instead of that endpoint.
pub(super) fn touch_gif_recent(
    recents: &mut Vec<GifRecentEntry>,
    gif: &crate::chat::GifItem,
) {
    let key = gif_identity_key(gif);
    let mut matched = false;
    for entry in recents.iter_mut() {
        entry.point /= 2;
        if gif_identity_key(&entry.gif) == key {
            entry.point += 100;
            entry.gif = gif.clone();
            matched = true;
        }
    }
    if !matched {
        recents.insert(
            0,
            GifRecentEntry {
                gif: gif.clone(),
                point: 100,
            },
        );
    }
    recents.sort_by(|a, b| b.point.cmp(&a.point));
    recents.truncate(32);
}

/// Geometry calculated for [`ZaloGuiApp::render_sticker_picker_popover`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct StickerPopoverLayout {
    pub rect: Rect,
    pub cols: usize,
    pub cell_size: f32,
    pub grid_gap: f32,
}

/// Compute non-clipping popover bounds anchored above `composer_rect` within `screen_rect`.
pub(super) fn compute_sticker_popover_layout(
    screen_rect: Rect,
    composer_rect: Rect,
    expanded: bool,
) -> StickerPopoverLayout {
    let max_w = (screen_rect.width() - 16.0).max(260.0);
    let target_w: f32 = if expanded { 540.0 } else { 384.0 };
    let width = target_w.min(max_w);

    let max_h = (composer_rect.top() - screen_rect.top() - 50.0).max(220.0);
    let target_h: f32 = if expanded { 468.0 } else { 408.0 };
    let height = target_h.min(max_h);

    let min_left = screen_rect.left() + 8.0;
    let max_left = (screen_rect.right() - 8.0 - width).max(min_left);
    let left = composer_rect.left().clamp(min_left, max_left);

    let min_top = screen_rect.top() + 44.0;
    let top = (composer_rect.top() - 6.0 - height).max(min_top);
    let rect = Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, height));

    let inner_grid_w = (width - 28.0).max(180.0);
    let grid_gap = 8.0_f32;
    let cols: usize = if width >= 490.0 {
        6
    } else if width >= 330.0 {
        4
    } else {
        3
    };
    let cell_max = 82.0_f32;
    let raw_cell = (inner_grid_w - grid_gap * (cols.saturating_sub(1) as f32) - 8.0) / (cols as f32);
    let cell_size = raw_cell.clamp(52.0_f32.min(cell_max), cell_max);

    StickerPopoverLayout {
        rect,
        cols,
        cell_size,
        grid_gap,
    }
}

fn sticker_thumb_url(cate_id: u64, sticker_id: u64) -> String {
    if cate_id == 0 && (1..=30).contains(&sticker_id) {
        format!(
            "https://stc-chat.zdn.vn/images/stickers/default/thumb/{sticker_id}.png"
        )
    } else {
        format!(
            "https://api.zaloapp.com/api/emoticon/sticker/webpc?eid={sticker_id}&size=130"
        )
    }
}

fn ui_ctx_or(ctx: &egui::Context) -> &egui::Context {
    ctx
}

fn sticker_mode_tab_btn(
    ui: &mut egui::Ui,
    icon: &str,
    label: &str,
    active: bool,
    pal: &ThemePalette,
) -> egui::Response {
    let text_col = if active { pal.primary } else { pal.text_secondary };
    let btn = egui::Button::new(
        RichText::new(format!("{icon} {label}"))
            .size(12.5)
            .color(text_col)
            .strong(),
    )
    .fill(if active { pal.bg_selected } else { Color32::TRANSPARENT })
    .stroke(Stroke::NONE)
    .rounding(Rounding::same(8.0))
    .min_size(Vec2::new(0.0, 28.0));
    ui.add(btn).on_hover_cursor(CursorIcon::PointingHand)
}

fn render_pack_subheader(
    ui: &mut egui::Ui,
    title: &str,
    count: usize,
    show_remove: bool,
    pal: &ThemePalette,
) -> bool {
    let mut remove_clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            RichText::new(title)
                .size(12.5)
                .color(pal.text_primary)
                .strong(),
        );
        if count > 0 {
            egui::Frame::none()
                .fill(pal.bg_input_track)
                .rounding(Rounding::same(6.0))
                .inner_margin(Margin::symmetric(6.0, 1.5))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(count.to_string())
                            .size(11.0)
                            .color(pal.text_muted),
                    );
                });
        }
        if show_remove {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let del_btn = egui::Button::new(
                    RichText::new(format!("{} Xoá", lucide::TRASH_2))
                        .size(11.5)
                        .color(pal.danger)
                        .strong(),
                )
                .fill(pal.soft_tint(pal.danger))
                .stroke(Stroke::NONE)
                .rounding(Rounding::same(6.0))
                .min_size(Vec2::new(0.0, 22.0));
                if ui
                    .add(del_btn)
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Gỡ bộ nhãn khỏi thanh nhanh")
                    .clicked()
                {
                    remove_clicked = true;
                }
            });
        }
    });
    remove_clicked
}

fn paint_dock_pack_tile(
    painter: &egui::Painter,
    rect: Rect,
    active: bool,
    hovered: bool,
    tex: Option<&TextureHandle>,
    pal: &ThemePalette,
) {
    if active {
        painter.rect_filled(rect, Rounding::same(8.0), pal.bg_selected);
        painter.rect_stroke(
            rect,
            Rounding::same(8.0),
            Stroke::new(1.5_f32, pal.primary),
        );
    } else if hovered {
        painter.rect_filled(rect, Rounding::same(8.0), pal.bg_hover);
    }
    if let Some(tex) = tex {
        paint_aspect_texture(painter, tex, rect, 26.0);
    } else {
        draw_icon_sticker(
            painter,
            rect.center(),
            15.0,
            if active { pal.primary } else { pal.text_muted },
        );
    }
}

fn paint_aspect_texture(
    painter: &egui::Painter,
    tex: &TextureHandle,
    container: Rect,
    max_side: f32,
) {
    let [tw, th] = tex.size();
    let tw_f = tw.max(1) as f32;
    let th_f = th.max(1) as f32;
    let scale = (max_side / tw_f).min(max_side / th_f);
    let draw_rect = Rect::from_center_size(container.center(), Vec2::new(tw_f * scale, th_f * scale));
    painter.image(
        tex.id(),
        draw_rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
}

fn draw_expand_arrows_icon(painter: &egui::Painter, center: Pos2, expanded: bool, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    let d = 5.0_f32;
    if expanded {
        painter.line_segment(
            [Pos2::new(center.x - d, center.y + d), Pos2::new(center.x - 1.5, center.y + 1.5)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x + d, center.y - d), Pos2::new(center.x + 1.5, center.y - 1.5)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x - 1.5, center.y + 1.5), Pos2::new(center.x - 5.0, center.y + 1.5)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x - 1.5, center.y + 1.5), Pos2::new(center.x - 1.5, center.y + 5.0)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x + 1.5, center.y - 1.5), Pos2::new(center.x + 5.0, center.y - 1.5)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x + 1.5, center.y - 1.5), Pos2::new(center.x + 1.5, center.y - 5.0)],
            s,
        );
    } else {
        painter.line_segment(
            [Pos2::new(center.x - d, center.y + d), Pos2::new(center.x + d, center.y - d)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x + 1.5, center.y - d), Pos2::new(center.x + d, center.y - d)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x + d, center.y - 1.5), Pos2::new(center.x + d, center.y - d)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x - 1.5, center.y + d), Pos2::new(center.x - d, center.y + d)],
            s,
        );
        painter.line_segment(
            [Pos2::new(center.x - d, center.y + 1.5), Pos2::new(center.x - d, center.y + d)],
            s,
        );
    }
}

const EMOJI_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "Cảm xúc",
        &[
            "😀", "😃", "😄", "😁", "😆", "😅", "😂", "🤣",
            "😊", "😇", "🙂", "🙃", "😉", "😌", "😍", "🥰",
            "😘", "😗", "😙", "😋", "😛", "😜", "🤪", "🤨",
            "🧐", "🤓", "😎", "🥳", "😏", "😒", "😞", "😔",
            "😢", "😭", "😡", "🤔",
        ],
    ),
    (
        "Cử chỉ & Tim",
        &[
            "👍", "👎", "👌", "✌️", "🤞", "🤟", "🤘", "👏",
            "🙌", "🙏", "🤝", "👋", "💪", "🫡", "🫶", "❤️",
            "🧡", "💛", "💚", "💙", "💜", "🔥", "✨", "💯",
        ],
    ),
    (
        "Động vật & Đồ ăn",
        &[
            "🐱", "🐶", "🐭", "🐹", "🐰", "🦊", "🐻", "🐼",
            "🐸", "🐥", "🌸", "🌹", "🍀", "🌈", "☕", "🧋",
            "🍺", "🍰", "🍕", "🍜", "🍙", "🍓", "🍉", "🍊",
        ],
    ),
    (
        "Công việc",
        &[
            "✅", "❌", "⭐", "🎉", "🎊", "🚀", "💡", "📌",
            "📎", "📝", "📅", "⏰", "💻", "📱", "🎧", "📷",
            "🔍", "🔒", "🔔", "💬", "⚡", "🏆", "🎯", "💼",
        ],
    ),
];

/// Extra Vietnamese search terms per [`EMOJI_CATEGORIES`] entry (same order), so the
/// local emoji filter matches a category by feeling or theme, not only by its name.
const EMOJI_CATEGORY_KEYWORDS: &[&[&str]] = &[
    &["cười", "vui", "buồn", "khóc", "giận", "yêu", "mặt", "hạnh phúc"],
    &["tay", "tim", "yêu", "thích", "chào", "cảm ơn", "mạnh", "ok"],
    &["mèo", "chó", "thú", "hoa", "ăn", "uống", "cà phê", "trà sữa"],
    &["xong", "đúng", "sai", "sao", "tiệc", "máy tính", "nhắc", "làm việc"],
];

/// Whether one emoji category matches the folded filter query: its display name or one
/// of its search keywords contains the query. An empty query matches every category.
fn emoji_category_matches(query_folded: &str, category_idx: usize) -> bool {
    if query_folded.is_empty() {
        return true;
    }
    let Some(&(name, _)) = EMOJI_CATEGORIES.get(category_idx) else {
        return false;
    };
    if fold_vn_search(name).contains(query_folded) {
        return true;
    }
    EMOJI_CATEGORY_KEYWORDS
        .get(category_idx)
        .is_some_and(|keywords| {
            keywords
                .iter()
                .any(|k| fold_vn_search(k).contains(query_folded))
        })
}

/// Emoji shown while the emoji filter has text: every glyph of a matching category, plus
/// any individual glyph containing the raw query. Empty for an empty query.
fn filtered_picker_emoji(query: &str) -> Vec<&'static str> {
    let query = query.trim();
    let folded = fold_vn_search(query);
    if folded.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for idx in 0..EMOJI_CATEGORIES.len() {
        let category_hit = emoji_category_matches(&folded, idx);
        for &emoji in EMOJI_CATEGORIES[idx].1 {
            if category_hit || emoji.contains(query) {
                out.push(emoji);
            }
        }
    }
    out
}

#[cfg(test)]
mod emoji_filter_tests {
    use super::*;

    #[test]
    fn keyword_table_covers_every_category() {
        assert_eq!(EMOJI_CATEGORY_KEYWORDS.len(), EMOJI_CATEGORIES.len());
        for (idx, keywords) in EMOJI_CATEGORY_KEYWORDS.iter().enumerate() {
            assert!(!keywords.is_empty(), "category {idx} needs search keywords");
        }
    }

    #[test]
    fn empty_query_matches_every_category_but_filters_nothing() {
        for idx in 0..EMOJI_CATEGORIES.len() {
            assert!(emoji_category_matches("", idx));
        }
        assert!(filtered_picker_emoji("").is_empty());
        assert!(!emoji_category_matches("zzz", EMOJI_CATEGORIES.len()));
    }

    #[test]
    fn filter_matches_vietnamese_keyword_without_accents() {
        let cuoi = filtered_picker_emoji("cuoi");
        assert_eq!(cuoi, EMOJI_CATEGORIES[0].1.to_vec());
        assert!(cuoi.contains(&"😭"));

        let yeu = filtered_picker_emoji("yêu");
        assert!(yeu.contains(&"🥰"));
        assert!(yeu.contains(&"❤️"));
    }

    #[test]
    fn filter_matches_category_name_and_literal_glyph() {
        let chi = filtered_picker_emoji("cử chỉ");
        assert_eq!(chi, EMOJI_CATEGORIES[1].1.to_vec());

        assert_eq!(filtered_picker_emoji("😀"), vec!["😀"]);
    }

    #[test]
    fn filter_unknown_query_yields_nothing() {
        assert!(filtered_picker_emoji("khong-co-gi").is_empty());
    }
}

#[cfg(test)]
mod sticker_popover_layout_tests {
    use super::compute_sticker_popover_layout;
    use eframe::egui::{Pos2, Rect, Vec2};

    #[test]
    fn compact_layout_uses_4_cols_inside_standard_window() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1020.0, 700.0));
        let composer = Rect::from_min_size(Pos2::new(362.0, 616.0), Vec2::new(658.0, 84.0));
        let layout = compute_sticker_popover_layout(screen, composer, false);
        assert_eq!(layout.cols, 4);
        assert!(layout.rect.bottom() <= composer.top());
        assert!(layout.rect.left() >= screen.left() + 8.0);
        assert!(layout.rect.right() <= screen.right() - 8.0);
        assert!(layout.rect.top() >= screen.top() + 44.0);
    }

    #[test]
    fn expanded_layout_uses_6_cols_and_grows_within_screen() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1020.0, 700.0));
        let composer = Rect::from_min_size(Pos2::new(362.0, 616.0), Vec2::new(658.0, 84.0));
        let compact = compute_sticker_popover_layout(screen, composer, false);
        let expanded = compute_sticker_popover_layout(screen, composer, true);
        assert_eq!(expanded.cols, 6);
        assert!(expanded.rect.width() > compact.rect.width());
        assert!(expanded.rect.height() >= compact.rect.height());
        assert!(expanded.rect.right() <= screen.right() - 8.0);
        assert!(expanded.rect.top() >= screen.top() + 44.0);
    }

    #[test]
    fn narrow_pane_layout_never_clips_or_overflows() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 360.0));
        let composer = Rect::from_min_size(Pos2::new(68.0, 286.0), Vec2::new(412.0, 74.0));
        let layout = compute_sticker_popover_layout(screen, composer, false);
        assert!(layout.rect.left() >= screen.left() + 8.0);
        assert!(layout.rect.right() <= screen.right() - 8.0);
        assert!(layout.rect.top() >= screen.top() + 44.0);
        assert!(layout.cols >= 3);
        assert!(layout.cell_size >= 52.0);
    }
}

#[cfg(test)]
mod gif_recent_tests {
    use super::*;

    fn gif(id: &str) -> crate::chat::GifItem {
        crate::chat::GifItem {
            id: id.to_string(),
            thumb: format!("https://media.giphy.com/{id}/n.gif"),
            href: format!("https://media.giphy.com/{id}/o.gif"),
            width: 480,
            height: 270,
            preview_url: None,
            hd_url: None,
        }
    }

    #[test]
    fn new_gif_enters_at_100_and_existing_points_halve() {
        let mut recents = vec![GifRecentEntry {
            gif: gif("a"),
            point: 100,
        }];
        touch_gif_recent(&mut recents, &gif("b"));
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0].gif.id, "b");
        assert_eq!(recents[0].point, 100);
        assert_eq!(recents[1].gif.id, "a");
        assert_eq!(recents[1].point, 50);
    }

    #[test]
    fn reused_gif_gains_100_after_halving_and_sorts_first() {
        let mut recents = vec![
            GifRecentEntry {
                gif: gif("a"),
                point: 100,
            },
            GifRecentEntry {
                gif: gif("b"),
                point: 60,
            },
        ];
        touch_gif_recent(&mut recents, &gif("b"));
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0].gif.id, "b");
        assert_eq!(recents[0].point, 130);
        assert_eq!(recents[1].gif.id, "a");
        assert_eq!(recents[1].point, 50);
    }

    #[test]
    fn empty_id_matches_by_href() {
        let mut first = gif("ignored");
        first.id = String::new();
        let mut recents = vec![GifRecentEntry {
            gif: first.clone(),
            point: 40,
        }];
        touch_gif_recent(&mut recents, &first);
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].point, 120);
    }
}
