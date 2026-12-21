use std::{
    borrow::Cow,
    collections::HashMap,
    str::FromStr,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// TODO List
/// - Add server locale support
/// - Use translations in the logs
/// - Open a public translation system, maybe a Crowdin like Minecraft?
/// - Add support for translations on commands descriptions
/// - Integrate custom translations with the plugins API
/// - Try to optimize code of '`to_translated`'
use crate::text::{TextComponentBase, TextContent, style::Style};

static VANILLA_EN_US_JSON: &str = include_str!("../../../assets/en_us_java.json");
/// The `renamed` map of vanilla's `lang/deprecated.json`: the text under each key belongs to its value.
static VANILLA_RENAMED_JSON: &str = include_str!("../../../assets/en_us_java_renamed.json");
static PUMPKIN_EN_US_JSON: &str = include_str!("../../../assets/translations/en_us.json");
static PUMPKIN_BRB_JSON: &str = include_str!("../../../assets/translations/brb.json");
static PUMPKIN_DE_DE_JSON: &str = include_str!("../../../assets/translations/de_de.json");
static PUMPKIN_ES_ES_JSON: &str = include_str!("../../../assets/translations/es_es.json");
static PUMPKIN_FR_FR_JSON: &str = include_str!("../../../assets/translations/fr_fr.json");
static PUMPKIN_HR_HR_JSON: &str = include_str!("../../../assets/translations/hr_hr.json");
static PUMPKING_IT_IT_JSON: &str = include_str!("../../../assets/translations/it_it.json");
static PUMPKIN_JA_JP_JSON: &str = include_str!("../../../assets/translations/ja_jp.json");
static PUMPKIN_KA_GE_JSON: &str = include_str!("../../../assets/translations/ka_ge.json");
static PUMPKIN_KO_KR_JSON: &str = include_str!("../../../assets/translations/ko_kr.json");
static PUMPKIN_NDS_DE_JSON: &str = include_str!("../../../assets/translations/nds_de.json");
static PUMPKIN_NL_BE_JSON: &str = include_str!("../../../assets/translations/nl_be.json");
static PUMPKIN_NL_NL_JSON: &str = include_str!("../../../assets/translations/nl_nl.json");
static PUMPKIN_RO_RO_JSON: &str = include_str!("../../../assets/translations/ro_ro.json");
static PUMPKIN_RU_RU_JSON: &str = include_str!("../../../assets/translations/ru_ru.json");
static PUMPKIN_SQ_AL_JSON: &str = include_str!("../../../assets/translations/sq_al.json");
static PUMPKIN_ZH_CN_JSON: &str = include_str!("../../../assets/translations/zh_cn.json");
static PUMPKIN_ZH_HK_JSON: &str = include_str!("../../../assets/translations/zh_hk.json");
static PUMPKIN_ZH_TW_JSON: &str = include_str!("../../../assets/translations/zh_tw.json");
static PUMPKIN_LZH_JSON: &str = include_str!("../../../assets/translations/lzh.json");
static PUMPKIN_TR_TR_JSON: &str = include_str!("../../../assets/translations/tr_tr.json");
static PUMPKIN_UK_UA_JSON: &str = include_str!("../../../assets/translations/uk_ua.json");
static PUMPKIN_VI_VN_JSON: &str = include_str!("../../../assets/translations/vi_vn.json");
static PUMPKIN_PT_BR_JSON: &str = include_str!("../../../assets/translations/pt_br.json");
static PUMPKIN_PL_PL_JSON: &str = include_str!("../../../assets/translations/pl_pl.json");
static BEDROCK_EN_US_LANG: &str = include_str!("../../../assets/en_us_bedrock.lang");

/// A character range representing a substitution placeholder within a translation string.
///
/// The range is inclusive and corresponds to the full placeholder span
/// (for example `%s` or `%1$s`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SubstitutionRange {
    /// Start byte index (inclusive).
    pub start: usize,
    /// End byte index (inclusive).
    pub end: usize,
}
impl SubstitutionRange {
    /// Returns the length of the range.
    #[must_use]
    pub const fn len(&self) -> usize {
        (self.end - self.start) + 1
    }
    /// Returns `true` if the range contains no characters.
    ///
    /// A range is considered empty when `start == end`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// Adds or overrides a single translation entry.
///
/// # Arguments
/// * `namespace`: The namespace of the translation key.
/// * `key`: The translation key without namespace.
/// * `translation`: The localized translation string.
/// * `locale`: The locale the translation belongs to.
static LOADED_LOCALES: [AtomicBool; Locale::COUNT] =
    [const { AtomicBool::new(false) }; Locale::COUNT];

const fn pumpkin_locale_json(locale: Locale) -> Option<&'static str> {
    match locale {
        Locale::Brb => Some(PUMPKIN_BRB_JSON),
        Locale::DeDe => Some(PUMPKIN_DE_DE_JSON),
        Locale::EsEs => Some(PUMPKIN_ES_ES_JSON),
        Locale::FrFr => Some(PUMPKIN_FR_FR_JSON),
        Locale::HrHr => Some(PUMPKIN_HR_HR_JSON),
        Locale::ItIt => Some(PUMPKING_IT_IT_JSON),
        Locale::JaJp => Some(PUMPKIN_JA_JP_JSON),
        Locale::KaGe => Some(PUMPKIN_KA_GE_JSON),
        Locale::KoKr => Some(PUMPKIN_KO_KR_JSON),
        Locale::NdsDe => Some(PUMPKIN_NDS_DE_JSON),
        Locale::NlBe => Some(PUMPKIN_NL_BE_JSON),
        Locale::NlNl => Some(PUMPKIN_NL_NL_JSON),
        Locale::RoRo => Some(PUMPKIN_RO_RO_JSON),
        Locale::RuRu => Some(PUMPKIN_RU_RU_JSON),
        Locale::SqAl => Some(PUMPKIN_SQ_AL_JSON),
        Locale::ZhCn => Some(PUMPKIN_ZH_CN_JSON),
        Locale::ZhHk => Some(PUMPKIN_ZH_HK_JSON),
        Locale::ZhTw => Some(PUMPKIN_ZH_TW_JSON),
        Locale::Lzh => Some(PUMPKIN_LZH_JSON),
        Locale::TrTr => Some(PUMPKIN_TR_TR_JSON),
        Locale::UkUa => Some(PUMPKIN_UK_UA_JSON),
        Locale::ViVn => Some(PUMPKIN_VI_VN_JSON),
        Locale::PtBr => Some(PUMPKIN_PT_BR_JSON),
        Locale::PlPl => Some(PUMPKIN_PL_PL_JSON),
        _ => None,
    }
}

fn ensure_locale_loaded(
    translations: &mut [HashMap<String, String>; Locale::COUNT],
    locale: Locale,
) {
    let idx = locale as usize;
    if locale == Locale::EnUs || LOADED_LOCALES[idx].load(Ordering::Acquire) {
        return;
    }
    if let Some(json) = pumpkin_locale_json(locale) {
        let parsed: HashMap<String, String> = serde_json::from_str(json).unwrap_or_default();
        if !parsed.is_empty() {
            let target = &mut translations[idx];
            target.reserve(parsed.len());
            for (key, value) in parsed {
                target.entry(format!("pumpkin:{key}")).or_insert(value);
            }
            target.shrink_to_fit();
        }
    }
    LOADED_LOCALES[idx].store(true, Ordering::Release);
}

pub fn add_translation<P: Into<String>>(namespace: P, key: P, translation: P, locale: Locale) {
    let mut translations = TRANSLATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_locale_loaded(&mut translations, locale);
    let namespaced_key = format!("{}:{}", namespace.into(), key.into()).to_lowercase();
    translations[locale as usize].insert(namespaced_key, translation.into());
}

/// Loads translations from a JSON string and registers them under a namespace.
///
/// # Arguments
/// * `namespace`: The namespace applied to all loaded keys.
/// * `file_path`: A JSON string containing a flat key-value translation map.
/// * `locale`: The locale the translations belong to.
pub fn add_translation_file<P: Into<String>>(namespace: P, file_path: P, locale: Locale) {
    let translations_map: HashMap<String, String> =
        serde_json::from_str(&file_path.into()).unwrap_or_default();
    if translations_map.is_empty() {
        // TODO: Handle the case where the file is empty or not found properly
        return;
    }

    let mut translations = TRANSLATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_locale_loaded(&mut translations, locale);
    let namespace = namespace.into();
    for (key, translation) in translations_map {
        let namespaced_key = format!("{namespace}:{key}").to_lowercase();
        translations[locale as usize].insert(namespaced_key, translation);
    }
}

/// Retrieves a translation for the given key and locale.
///
/// # Arguments
/// * `key`: The fully qualified `namespace:key`.
/// * `locale`: The requested locale.
///
/// # Returns
/// The localized translation. Falls back to `en_us` or the key itself if not found.
static BEDROCK_TRANSLATIONS: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for line in BEDROCK_EN_US_LANG.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('/') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            map.insert(key.trim().to_lowercase(), value.trim());
        }
    }
    map.shrink_to_fit();
    map
});

pub fn get_translation(key: &str, locale: Locale) -> String {
    let key = key.to_lowercase();
    {
        let mut translations = TRANSLATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_locale_loaded(&mut translations, locale);
        if let Some(found) = translations[locale as usize]
            .get(&key)
            .or_else(|| translations[Locale::EnUs as usize].get(&key))
        {
            return found.clone();
        }
    }
    let bare = key
        .strip_prefix("minecraft:")
        .or_else(|| key.strip_prefix("pumpkin:"))
        .unwrap_or(&key);
    BEDROCK_TRANSLATIONS
        .get(bare)
        .map_or(key, |&value| value.to_owned())
}

/// Returns whether `key` exists in Bedrock's bundled translation table.
#[must_use]
pub fn has_bedrock_translation(key: &str) -> bool {
    let key = key.to_lowercase();
    !key.starts_with("minecraft:")
        && !key.starts_with("pumpkin:")
        && BEDROCK_TRANSLATIONS.contains_key(&key)
}

/// Looks up a translation for Bedrock formatting, preferring Bedrock's key and falling back to Java.
#[must_use]
pub fn get_bedrock_translation(
    translate: &str,
    bedrock_translate: Option<&str>,
    locale: Locale,
) -> String {
    let lookup_bare = |key: &str| {
        BEDROCK_TRANSLATIONS
            .get(&key.to_lowercase())
            .map(|&value| value.to_owned())
    };
    if let Some(found) = bedrock_translate.and_then(lookup_bare) {
        return found;
    }
    if let Some(found) = lookup_bare(translate) {
        return found;
    }
    let java_key = format!("minecraft:{translate}").to_lowercase();
    let found = get_translation(&java_key, locale);
    if found == java_key {
        bedrock_translate.unwrap_or(translate).to_string()
    } else {
        found
    }
}

/// What a `%` in a translation string introduces.
enum Placeholder {
    /// `%%`, which stands for a single literal `%`.
    Escape,
    /// `%<conversion>`, which takes the next substitution in order.
    Next,
    /// `%<digits>$<conversion>`, which takes the substitution at that one-based
    /// index.
    Indexed(usize),
}

/// Whether `byte` closes a placeholder. The shipped tables use `s` and `d`
/// (`en_us_bedrock.lang` is where the `%d` forms come from), and every
/// conversion is substituted the same way here, so the letter only marks the
/// end of the token.
const fn is_conversion(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

/// Classifies the `%` at `start`, returning what it introduces together with the
/// inclusive byte index it ends at.
///
/// Returns `None` when the `%` starts nothing this module understands, such as a
/// trailing `%` or digits with no conversion after them; those are literal text.
/// The end is reported rather than assumed because a [`SubstitutionRange`] has to
/// span the whole placeholder for the callers that resume reading at `end + 1`.
fn placeholder_at(bytes: &[u8], start: usize) -> Option<(Placeholder, usize)> {
    let after = start + 1;
    match bytes.get(after) {
        Some(&b'%') => return Some((Placeholder::Escape, after)),
        Some(&byte) if is_conversion(byte) => return Some((Placeholder::Next, after)),
        _ => {}
    }

    let mut end = after;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end == after
        || bytes.get(end) != Some(&b'$')
        || !bytes.get(end + 1).copied().is_some_and(is_conversion)
    {
        return None;
    }

    // Saturating so that an absurdly long run of digits still lands on the last
    // substitution instead of failing to parse.
    let index = bytes[after..end].iter().fold(0usize, |index, digit| {
        index
            .saturating_mul(10)
            .saturating_add(usize::from(digit - b'0'))
    });
    Some((Placeholder::Indexed(index), end + 1))
}

/// Reorders substitution placeholders within a translation string.
///
/// # Arguments
/// * `translation`: The raw translation string containing placeholders.
/// * `with`: Substitution components to insert into the placeholders.
///
/// # Returns
/// A tuple containing the reordered components and their substitution ranges.
#[must_use]
pub fn reorder_substitutions(
    translation: &str,
    with: Vec<TextComponentBase>,
) -> (Vec<TextComponentBase>, Vec<SubstitutionRange>) {
    fn literal(text: &'static str) -> TextComponentBase {
        TextComponentBase {
            content: Box::new(TextContent::Text { text: text.into() }),
            style: Box::new(Style::default()),
            extra: vec![],
        }
    }

    // A placeholder may repeat an index (`%1$s ... %1$s`), so the arguments are
    // read from rather than drained. Freeze them for that read-only access.
    let with = with.into_boxed_slice();

    let bytes = translation.as_bytes();
    let mut substitutions: Vec<TextComponentBase> = vec![];
    let mut ranges: Vec<SubstitutionRange> = vec![];
    let mut next_idx = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'%' || (i > 0 && bytes[i - 1] == b'\\') {
            i += 1;
            continue;
        }
        let Some((placeholder, end)) = placeholder_at(bytes, i) else {
            i += 1;
            continue;
        };

        substitutions.push(match placeholder {
            Placeholder::Escape => literal("%"),
            Placeholder::Next => {
                let taken = with.get(next_idx).cloned().unwrap_or_else(|| literal(""));
                next_idx += 1;
                taken
            }
            Placeholder::Indexed(index) => with
                .get(index.clamp(1, with.len().max(1)) - 1)
                .cloned()
                .unwrap_or_else(|| literal("")),
        });
        ranges.push(SubstitutionRange { start: i, end });
        i = end + 1;
    }

    (substitutions, ranges)
}

/// Substitutes placeholders in `translation` using `render` to format each component.
#[must_use]
pub fn substitute_translation(
    translation: &str,
    with: Vec<TextComponentBase>,
    render: impl Fn(TextComponentBase) -> String,
) -> String {
    if with.is_empty() || !translation.contains('%') {
        return translation.to_string();
    }

    let (substitutions, indices) = reorder_substitutions(translation, with);
    let mut result = String::new();
    let mut pos = 0;

    for (idx, &range) in indices.iter().enumerate() {
        let sub_idx = idx.clamp(0, substitutions.len() - 1);
        let substitution = render(substitutions[sub_idx].clone());

        result.push_str(&translation[pos..range.start]);
        result.push_str(&substitution);
        pos = range.end + 1;
    }

    result.push_str(&translation[pos..]);
    result
}

/// Resolves a translation into formatted console output.
///
/// # Arguments
/// * `namespaced_key`: The fully qualified `namespace:key`.
/// * `locale`: The requested locale.
/// * `with`: Substitution components used to replace placeholders.
///
/// # Returns
/// The resolved and formatted translation string.
pub fn translation_to_pretty<P: Into<Cow<'static, str>>>(
    namespaced_key: P,
    locale: Locale,
    with: Vec<TextComponentBase>,
) -> String {
    let translation = get_translation(&namespaced_key.into(), locale);
    substitute_translation(&translation, with, TextComponentBase::to_pretty_console)
}

/// Resolves a translation into plain text.
///
/// # Arguments
/// * `namespaced_key`: The fully qualified `namespace:key`.
/// * `locale`: The requested locale.
/// * `with`: Substitution components used to replace placeholders.
///
/// # Returns
/// The resolved translation as plain text.
pub fn get_translation_text<P: Into<Cow<'static, str>>>(
    namespaced_key: P,
    locale: Locale,
    with: Vec<TextComponentBase>,
) -> String {
    let translation = get_translation(&namespaced_key.into(), locale);
    substitute_translation(&translation, with, |sub| sub.get_text(locale))
}

pub static TRANSLATIONS: LazyLock<Mutex<[HashMap<String, String>; Locale::COUNT]>> =
    LazyLock::new(|| {
        let mut array: [HashMap<String, String>; Locale::COUNT] =
            std::array::from_fn(|_| HashMap::new());
        let mut vanilla_en_us: HashMap<String, String> =
            serde_json::from_str(VANILLA_EN_US_JSON).unwrap_or_default();
        let renamed: HashMap<String, String> =
            serde_json::from_str(VANILLA_RENAMED_JSON).unwrap_or_default();
        for (from, to) in renamed {
            if let Some(text) = vanilla_en_us.get(&from).cloned() {
                vanilla_en_us.insert(to, text);
            }
        }
        let pumpkin_en_us: HashMap<String, String> =
            serde_json::from_str(PUMPKIN_EN_US_JSON).unwrap_or_default();

        let en_us = &mut array[Locale::EnUs as usize];
        en_us.reserve(vanilla_en_us.len() + pumpkin_en_us.len());
        for (key, value) in vanilla_en_us {
            let mut full = String::with_capacity(10 + key.len());
            full.push_str("minecraft:");
            if key.is_ascii() {
                full.push_str(&key);
                full[10..].make_ascii_lowercase();
            } else {
                for ch in key.chars() {
                    full.extend(ch.to_lowercase());
                }
            }
            en_us.insert(full, value);
        }
        for (key, value) in pumpkin_en_us {
            let mut full = String::with_capacity(8 + key.len());
            full.push_str("pumpkin:");
            full.push_str(&key);
            en_us.insert(full, value);
        }
        en_us.shrink_to_fit();

        Mutex::new(array)
    });

/// Supported locales for translations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Locale {
    AfZa,
    ArSa,
    AstEs,
    AzAz,
    BaRu,
    Bar,
    BeBy,
    BgBg,
    BrFr,
    Brb,
    BsBa,
    CaEs,
    CsCz,
    CyGb,
    DaDk,
    DeAt,
    DeCh,
    DeDe,
    ElGr,
    EnAu,
    EnCa,
    EnGb,
    EnNz,
    EnPt,
    EnUd,
    EnUs,
    Enp,
    Enws,
    EoUy,
    EsAr,
    EsCl,
    EsEc,
    EsEs,
    EsMx,
    EsUy,
    EsVe,
    Esan,
    EtEe,
    EuEs,
    FaIr,
    FiFi,
    FilPh,
    FoFo,
    FrCa,
    FrFr,
    FraDe,
    FurIt,
    FyNl,
    GaIe,
    GdGb,
    GlEs,
    HawUs,
    HeIl,
    HiIn,
    HrHr,
    HuHu,
    HyAm,
    IdId,
    IgNg,
    IoEn,
    IsIs,
    Isv,
    ItIt,
    JaJp,
    JboEn,
    KaGe,
    KkKz,
    KnIn,
    KoKr,
    Ksh,
    KwGb,
    LaLa,
    LbLu,
    LiLi,
    Lmo,
    LoLa,
    LolUs,
    LtLt,
    LvLv,
    Lzh,
    MkMk,
    MnMn,
    MsMy,
    MtMt,
    Nah,
    NdsDe,
    NlBe,
    NlNl,
    NnNo,
    NoNo,
    OcFr,
    Ovd,
    PlPl,
    PtBr,
    PtPt,
    QyaAa,
    RoRo,
    Rpr,
    RuRu,
    RyUa,
    SahSah,
    SeNo,
    SkSk,
    SlSi,
    SoSo,
    SqAl,
    SrCs,
    SrSp,
    SvSe,
    Sxu,
    Szl,
    TaIn,
    ThTh,
    TlPh,
    TlhAa,
    Tok,
    TrTr,
    TtRu,
    UkUa,
    ValEs,
    VecIt,
    ViVn,
    YiDe,
    YoNg,
    ZhCn,
    ZhHk,
    ZhTw,
    ZlmArab,
}

impl Locale {
    pub const COUNT: usize = Self::ZlmArab as usize + 1;
}

impl FromStr for Locale {
    type Err = ();

    #[expect(clippy::too_many_lines)]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "af_za" => Ok(Self::AfZa),       // Afrikaans (Suid-Afrika)
            "ar_sa" => Ok(Self::ArSa),       // Arabic
            "ast_es" => Ok(Self::AstEs),     // Asturian
            "az_az" => Ok(Self::AzAz),       // Azerbaijani
            "ba_ru" => Ok(Self::BaRu),       // Bashkir
            "bar" => Ok(Self::Bar),          // Bavarian
            "be_by" => Ok(Self::BeBy),       // Belarusian
            "bg_bg" => Ok(Self::BgBg),       // Bulgarian
            "br_fr" => Ok(Self::BrFr),       // Breton
            "brb" => Ok(Self::Brb),          // Brabantian
            "bs_ba" => Ok(Self::BsBa),       // Bosnian
            "ca_es" => Ok(Self::CaEs),       // Catalan
            "cs_cz" => Ok(Self::CsCz),       // Czech
            "cy_gb" => Ok(Self::CyGb),       // Welsh
            "da_dk" => Ok(Self::DaDk),       // Danish
            "de_at" => Ok(Self::DeAt),       // Austrian German
            "de_ch" => Ok(Self::DeCh),       // Swiss German
            "de_de" => Ok(Self::DeDe),       // German
            "el_gr" => Ok(Self::ElGr),       // Greek
            "en_au" => Ok(Self::EnAu),       // Australian English
            "en_ca" => Ok(Self::EnCa),       // Canadian English
            "en_gb" => Ok(Self::EnGb),       // British English
            "en_nz" => Ok(Self::EnNz),       // New Zealand English
            "en_pt" => Ok(Self::EnPt),       // Pirate English
            "en_ud" => Ok(Self::EnUd),       // Upside down British English
            "enp" => Ok(Self::Enp),          // Modern English minus borrowed words
            "enws" => Ok(Self::Enws),        // Early Modern English
            "eo_uy" => Ok(Self::EoUy),       // Esperanto
            "es_ar" => Ok(Self::EsAr),       // Argentinian Spanish
            "es_cl" => Ok(Self::EsCl),       // Chilean Spanish
            "es_ec" => Ok(Self::EsEc),       // Ecuadorian Spanish
            "es_es" => Ok(Self::EsEs),       // European Spanish
            "es_mx" => Ok(Self::EsMx),       // Mexican Spanish
            "es_uy" => Ok(Self::EsUy),       // Uruguayan Spanish
            "es_ve" => Ok(Self::EsVe),       // Venezuelan Spanish
            "esan" => Ok(Self::Esan),        // Andalusian
            "et_ee" => Ok(Self::EtEe),       // Estonian
            "eu_es" => Ok(Self::EuEs),       // Basque
            "fa_ir" => Ok(Self::FaIr),       // Persian
            "fi_fi" => Ok(Self::FiFi),       // Finnish
            "fil_ph" => Ok(Self::FilPh),     // Filipino
            "fo_fo" => Ok(Self::FoFo),       // Faroese
            "fr_ca" => Ok(Self::FrCa),       // Canadian French
            "fr_fr" => Ok(Self::FrFr),       // European French
            "fra_de" => Ok(Self::FraDe),     // East Franconian
            "fur_it" => Ok(Self::FurIt),     // Friulian
            "fy_nl" => Ok(Self::FyNl),       // Frisian
            "ga_ie" => Ok(Self::GaIe),       // Irish
            "gd_gb" => Ok(Self::GdGb),       // Scottish Gaelic
            "gl_es" => Ok(Self::GlEs),       // Galician
            "haw_us" => Ok(Self::HawUs),     // Hawaiian
            "he_il" => Ok(Self::HeIl),       // Hebrew
            "hi_in" => Ok(Self::HiIn),       // Hindi
            "hr_hr" => Ok(Self::HrHr),       // Croatian
            "hu_hu" => Ok(Self::HuHu),       // Hungarian
            "hy_am" => Ok(Self::HyAm),       // Armenian
            "id_id" => Ok(Self::IdId),       // Indonesian
            "ig_ng" => Ok(Self::IgNg),       // Igbo
            "io_en" => Ok(Self::IoEn),       // Ido
            "is_is" => Ok(Self::IsIs),       // Icelandic
            "isv" => Ok(Self::Isv),          // Interslavic
            "it_it" => Ok(Self::ItIt),       // Italian
            "ja_jp" => Ok(Self::JaJp),       // Japanese
            "jbo_en" => Ok(Self::JboEn),     // Lojban
            "ka_ge" => Ok(Self::KaGe),       // Georgian
            "kk_kz" => Ok(Self::KkKz),       // Kazakh
            "kn_in" => Ok(Self::KnIn),       // Kannada
            "ko_kr" => Ok(Self::KoKr),       // Korean
            "ksh" => Ok(Self::Ksh),          // Kölsch/Ripuarian
            "kw_gb" => Ok(Self::KwGb),       // Cornish
            "la_la" => Ok(Self::LaLa),       // Latin
            "lb_lu" => Ok(Self::LbLu),       // Luxembourgish
            "li_li" => Ok(Self::LiLi),       // Limburgish
            "lmo" => Ok(Self::Lmo),          // Lombard
            "lo_la" => Ok(Self::LoLa),       // Lao
            "lol_us" => Ok(Self::LolUs),     // LOLCAT
            "lt_lt" => Ok(Self::LtLt),       // Lithuanian
            "lv_lv" => Ok(Self::LvLv),       // Latvian
            "lzh" => Ok(Self::Lzh),          // Classical Chinese
            "mk_mk" => Ok(Self::MkMk),       // Macedonian
            "mn_mn" => Ok(Self::MnMn),       // Mongolian
            "ms_my" => Ok(Self::MsMy),       // Malay
            "mt_mt" => Ok(Self::MtMt),       // Maltese
            "nah" => Ok(Self::Nah),          // Nahuatl
            "nds_de" => Ok(Self::NdsDe),     // Low German
            "nl_be" => Ok(Self::NlBe),       // Dutch, Flemish
            "nl_nl" => Ok(Self::NlNl),       // Dutch
            "nn_no" => Ok(Self::NnNo),       // Norwegian Nynorsk
            "no_no" => Ok(Self::NoNo),       // Norwegian Bokmål
            "oc_fr" => Ok(Self::OcFr),       // Occitan
            "ovd" => Ok(Self::Ovd),          // Elfdalian
            "pl_pl" => Ok(Self::PlPl),       // Polish
            "pt_br" => Ok(Self::PtBr),       // Brazilian Portuguese
            "pt_pt" => Ok(Self::PtPt),       // European Portuguese
            "qya_aa" => Ok(Self::QyaAa),     // Quenya (Form of Elvish from LOTR)
            "ro_ro" => Ok(Self::RoRo),       // Romanian
            "rpr" => Ok(Self::Rpr),          // Russian (Pre-revolutionary)
            "ru_ru" => Ok(Self::RuRu),       // Russian
            "ry_ua" => Ok(Self::RyUa),       // Rusyn
            "sah_sah" => Ok(Self::SahSah),   // Yakut
            "se_no" => Ok(Self::SeNo),       // Northern Sami
            "sk_sk" => Ok(Self::SkSk),       // Slovak
            "sl_si" => Ok(Self::SlSi),       // Slovenian
            "so_so" => Ok(Self::SoSo),       // Somali
            "sq_al" => Ok(Self::SqAl),       // Albanian
            "sr_cs" => Ok(Self::SrCs),       // Serbian (Latin)
            "sr_sp" => Ok(Self::SrSp),       // Serbian (Cyrillic)
            "sv_se" => Ok(Self::SvSe),       // Swedish
            "sxu" => Ok(Self::Sxu),          // Upper Saxon German
            "szl" => Ok(Self::Szl),          // Silesian
            "ta_in" => Ok(Self::TaIn),       // Tamil
            "th_th" => Ok(Self::ThTh),       // Thai
            "tl_ph" => Ok(Self::TlPh),       // Tagalog
            "tlh_aa" => Ok(Self::TlhAa),     // Klingon
            "tok" => Ok(Self::Tok),          // Toki Pona
            "tr_tr" => Ok(Self::TrTr),       // Turkish
            "tt_ru" => Ok(Self::TtRu),       // Tatar
            "uk_ua" => Ok(Self::UkUa),       // Ukrainian
            "val_es" => Ok(Self::ValEs),     // Valencian
            "vec_it" => Ok(Self::VecIt),     // Venetian
            "vi_vn" => Ok(Self::ViVn),       // Vietnamese
            "yi_de" => Ok(Self::YiDe),       // Yiddish
            "yo_ng" => Ok(Self::YoNg),       // Yoruba
            "zh_cn" => Ok(Self::ZhCn),       // Chinese Simplified (China; Mandarin)
            "zh_hk" => Ok(Self::ZhHk),       // Chinese Traditional (Hong Kong; Mix)
            "zh_tw" => Ok(Self::ZhTw),       // Chinese Traditional (Taiwan; Mandarin)
            "zlm_arab" => Ok(Self::ZlmArab), // Malay (Jawi)
            _ => Ok(Self::EnUs),             // Default to English (US) if not found
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_vanilla_keys_carry_the_new_text() {
        assert_eq!(
            get_translation(
                "minecraft:commands.effect.give.success.single",
                Locale::EnUs
            ),
            "Applied %s effect(s) to %s"
        );
        assert_eq!(
            get_translation("minecraft:gamerule.minecraft.pvp", Locale::EnUs),
            "Enable pvp"
        );
    }
}
