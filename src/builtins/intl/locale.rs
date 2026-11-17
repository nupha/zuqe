// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

//! ECMA-402 `Intl.Locale` (搂10).

use icu::locale::Locale as IcuLocale;

use crate::{
    ScopedContext,
    error::JSResult,
    function::{CallContext, FieldDef},
    gc_lite::{GcTrace, GcTraceCtx},
    object::{JS_PROP_C_W_E, JS_PROP_CONFIGURABLE, PayloadPtr},
    value::JSValue,
};

use super::common::{
    canonicalize_locale, get_options_object, get_string_option, locale_to_string, make_str,
    require_new_target, to_utf8_string, values_to_array,
};

/// Opaque payload holding the ICU4X locale for a `Locale` instance. Tags that
/// are valid but unrepresentable in ICU4X (grandfathered like `posix`) keep
/// their raw string for `toString`/`baseName`.
#[derive(Debug)]
pub struct LocaleData {
    pub(crate) locale: IcuLocale,
    pub(crate) raw: Option<String>,
    /// Canonical first-day-of-week string ("mon".."sun"), if set via option or
    /// the `fw` Unicode extension key.
    pub(crate) first_day_of_week: Option<String>,
}

impl GcTrace for LocaleData {
    fn trace(&self, _tr: &mut GcTraceCtx) {}
}

crate::def_native_object!(
    builtin,
    "Locale",
    CLASS_DEF_LOCALE,
    class_id: (crate::JS_CLASS_INTL_LOCALE, crate::Atom::CONST_Locale),
    crate::builtins::intl::locale::LocaleData,
    js_locale_proto_funcs,
    Some(crate::class::ClassCtorDef::new(js_locale_constructor, 1, true))
);

/// UN M.49 numeric region codes mapped to canonical alpha-2 (UTS 35
/// territoryAlias; partial table covering common codes).
// ponytail: partial alias table, extend when more numeric regions are exercised
const NUMERIC_REGION_ALIAS: &[(&str, &str)] = &[
    ("036", "AU"),
    ("040", "AT"),
    ("056", "BE"),
    ("076", "BR"),
    ("124", "CA"),
    ("156", "CN"),
    ("158", "TW"),
    ("203", "CZ"),
    ("208", "DK"),
    ("246", "FI"),
    ("250", "FR"),
    ("276", "DE"),
    ("300", "GR"),
    ("344", "HK"),
    ("356", "IN"),
    ("360", "ID"),
    ("372", "IE"),
    ("380", "IT"),
    ("392", "JP"),
    ("408", "KP"),
    ("410", "KR"),
    ("442", "LU"),
    ("458", "MY"),
    ("484", "MX"),
    ("528", "NL"),
    ("554", "NZ"),
    ("578", "NO"),
    ("608", "PH"),
    ("616", "PL"),
    ("620", "PT"),
    ("643", "RU"),
    ("702", "SG"),
    ("704", "VN"),
    ("705", "SI"),
    ("724", "ES"),
    ("752", "SE"),
    ("756", "CH"),
    ("764", "TH"),
    ("792", "TR"),
    ("804", "UA"),
    ("818", "EG"),
    ("826", "GB"),
    ("840", "US"),
];

pub(crate) fn js_locale_constructor(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    require_new_target(ctx, cc.this())?;

    // The tag must be a String or an Object; anything else is a TypeError.
    let tag_val = cc.arg(0);
    if !tag_val.is_string() && !tag_val.is_object() {
        return Err(ctx.throw_type_error("tag must be a string or object"));
    }
    let tag = to_utf8_string(ctx, tag_val)?;
    let data = build_locale_data(ctx, &tag)?;

    let options = get_options_object(ctx, cc.arg(1))?;
    let mut data = match options {
        Some(obj) => apply_locale_options(ctx, data, obj)?,
        None => data,
    };
    // The `cel-gaulish` grandfathered alias also covers `cel` + the variant
    // `gaulish` (CLDR languageAlias), collapsing to plain `xtg`.
    if data.locale.id.language.to_string() == "cel"
        && data
            .locale
            .id
            .variants
            .iter()
            .any(|v| v.to_string() == "gaulish")
        && let Ok(xtg) = "xtg".parse::<icu::locale::LanguageIdentifier>()
    {
        data.locale.id = xtg;
    }
    if data.first_day_of_week.is_none() {
        data.first_day_of_week = first_day_from_locale(&data.locale);
    }

    ctx.ordinary_create_from_constructor_payload(
        cc.this(),
        PayloadPtr::new(crate::JS_CLASS_INTL_LOCALE, data),
    )
    .map(JSValue::from)
}

/// Canonicalize `tag` into a `LocaleData`; RangeError when invalid.
fn build_locale_data(ctx: &mut ScopedContext, tag: &str) -> Result<LocaleData, i32> {
    // Structural validity comes first: irregular grandfathered tags without a
    // regular interpretation (`i-default`, `zh-min`) throw even though
    // CanonicalizeLocaleList accepts them elsewhere.
    let lower = tag.to_ascii_lowercase();
    if !super::common::is_structurally_valid_language_tag(&lower) {
        return Err(ctx.throw_range_error("Invalid language tag"));
    }
    // Preferred-value mappings apply next.
    if let Some(loc) = canonicalize_locale(ctx, tag)? {
        return Ok(LocaleData {
            locale: loc,
            raw: None,
            first_day_of_week: None,
        });
    }
    // Structurally valid but unrepresentable in ICU4X (`posix`) stays raw.
    Ok(LocaleData {
        locale: "und".parse().unwrap(),
        raw: Some(lower),
        first_day_of_week: None,
    })
}

fn js_locale_getters(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this_obj = cc
        .this()
        .as_object()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let this = this_obj
        .payload_intl_locale()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let raw = this.raw.clone();
    let l = &this.locale;
    Ok(match cc.magic() {
        0 => match &raw {
            Some(raw) => make_str(ctx, raw.as_bytes().to_vec())?, // toString
            None => locale_to_string(ctx, l)?,
        },
        1 => make_str(ctx, l.id.language.to_string().into_bytes())?, // language
        2 => match l.id.script {
            // script
            Some(s) => make_str(ctx, s.to_string().into_bytes())?,
            None => JSValue::UNDEFINED,
        },
        3 => match l.id.region {
            // region
            Some(r) => make_str(ctx, r.to_string().into_bytes())?,
            None => JSValue::UNDEFINED,
        },
        4 => match &raw {
            // baseName
            Some(raw) => make_str(ctx, raw.as_bytes().to_vec())?,
            None => make_str(ctx, l.id.to_string().into_bytes())?,
        },
        5 => keyword_getter(ctx, l, "ca")?,  // calendar
        6 => keyword_getter(ctx, l, "co")?,  // collation
        7 => keyword_getter(ctx, l, "nu")?,  // numberingSystem
        8 => variants_getter(ctx, l)?,       // variants
        9 => keyword_getter(ctx, l, "kf")?,  // caseFirst
        10 => keyword_getter(ctx, l, "hc")?, // hourCycle
        11 => JSValue::from(
            // numeric: boolean, false when absent
            super::common::locale_extension_raw(l, "kn").is_some_and(|v| v.is_empty()),
        ),
        12 => match &this.first_day_of_week {
            Some(v) => make_str(ctx, v.as_bytes().to_vec())?,
            None => JSValue::UNDEFINED,
        },
        _ => unreachable!(),
    })
}

/// Read a Unicode extension keyword from the locale (`None` 锟?undefined).
/// Key-only keywords serialize as "".
fn keyword_getter(ctx: &mut ScopedContext, l: &IcuLocale, key: &str) -> Result<JSValue, i32> {
    Ok(match super::common::locale_extension_raw(l, key) {
        Some(v) => make_str(ctx, v.into_bytes())?,
        None => JSValue::UNDEFINED,
    })
}

/// The variant subtags joined by "-", or undefined when there are none.
fn variants_getter(ctx: &mut ScopedContext, l: &IcuLocale) -> Result<JSValue, i32> {
    if l.id.variants.is_empty() {
        return Ok(JSValue::UNDEFINED);
    }
    let joined =
        l.id.variants
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("-");
    make_str(ctx, joined.into_bytes())
}

const js_locale_proto_funcs: &[FieldDef] = &[
    FieldDef::FUNC("toString", 0, js_locale_getters, 0),
    FieldDef::GETSET("language", Some(js_locale_getters), None, 1),
    FieldDef::GETSET("script", Some(js_locale_getters), None, 2),
    FieldDef::GETSET("region", Some(js_locale_getters), None, 3),
    FieldDef::GETSET("baseName", Some(js_locale_getters), None, 4),
    FieldDef::GETSET("calendar", Some(js_locale_getters), None, 5),
    FieldDef::GETSET("collation", Some(js_locale_getters), None, 6),
    FieldDef::GETSET("numberingSystem", Some(js_locale_getters), None, 7),
    FieldDef::GETSET("variants", Some(js_locale_getters), None, 8),
    FieldDef::GETSET("caseFirst", Some(js_locale_getters), None, 9),
    FieldDef::GETSET("hourCycle", Some(js_locale_getters), None, 10),
    FieldDef::GETSET("numeric", Some(js_locale_getters), None, 11),
    FieldDef::GETSET("firstDayOfWeek", Some(js_locale_getters), None, 12),
    FieldDef::FUNC("maximize", 0, js_locale_maximize, 0),
    FieldDef::FUNC("minimize", 0, js_locale_minimize, 0),
    FieldDef::FUNC("getCalendars", 0, js_locale_get_calendars, 0),
    FieldDef::FUNC("getCollations", 0, js_locale_get_collations, 0),
    FieldDef::FUNC("getHourCycles", 0, js_locale_get_hour_cycles, 0),
    FieldDef::FUNC("getNumberingSystems", 0, js_locale_get_numbering_systems, 0),
    FieldDef::FUNC("getTextInfo", 0, js_locale_get_text_info, 0),
    FieldDef::FUNC("getTimeZones", 0, js_locale_get_time_zones, 0),
    FieldDef::FUNC("getWeekInfo", 0, js_locale_get_week_info, 0),
    FieldDef::STR("[Symbol.toStringTag]", "Intl.Locale", JS_PROP_CONFIGURABLE),
];

/// Maximize `id` (Add Likely Subtags), patching the root-language rows that
/// ICU4X 2.3 compiled data leaves unchanged.
// ponytail: partial fallback table for und rows; extend when more are hit
fn maximize_id(id: &mut icu::locale::LanguageIdentifier) {
    let expander = icu::locale::LocaleExpander::new_extended();
    if id.language.to_string() == "und" {
        expander.maximize(id);
        if id.language.to_string() != "und" {
            return;
        }
        let region = id.region.map(|r| r.to_string());
        let script = id.script.map(|s| s.to_string());
        // (script, region): likely language / script / region subtags.
        let (lang, def_script, def_region): (&str, Option<&str>, Option<&str>) =
            match (script.as_deref(), region.as_deref()) {
                (None, None) => ("en", Some("Latn"), Some("US")),
                (None, Some("150")) => ("en", Some("Latn"), Some("150")),
                (s, Some("AQ")) if s.is_none() || s == Some("Latn") => {
                    ("en", Some("Latn"), Some("AQ"))
                }
                _ => return,
            };
        if let Ok(l) = lang.parse() {
            id.language = l;
        }

        if id.script.is_none()
            && def_script.is_some()
            && let Ok(s) = def_script.unwrap().parse()
        {
            id.script = Some(s);
        }

        if id.region.is_none()
            && def_region.is_some()
            && let Ok(r) = def_region.unwrap().parse()
        {
            id.region = Some(r);
        }
    } else {
        expander.maximize(id);
    }
}

fn js_locale_maximize(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this_obj = cc
        .this()
        .as_object()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let this = this_obj
        .payload_intl_locale()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let mut l = this.locale.clone();
    maximize_id(&mut l.id);
    let data = LocaleData {
        locale: l,
        raw: this.raw.clone(),
        first_day_of_week: this.first_day_of_week.clone(),
    };
    ctx.ordinary_create_from_constructor_payload(
        cc.this(),
        PayloadPtr::new(crate::JS_CLASS_INTL_LOCALE, data),
    )
    .map(JSValue::from)
}

fn js_locale_minimize(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this_obj = cc
        .this()
        .as_object()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let this = this_obj
        .payload_intl_locale()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let mut l = this.locale.clone();
    // RemoveLikelySubtags is defined as remove(add(x)).
    maximize_id(&mut l.id);
    icu::locale::LocaleExpander::new_extended().minimize(&mut l.id);
    let data = LocaleData {
        locale: l,
        raw: this.raw.clone(),
        first_day_of_week: this.first_day_of_week.clone(),
    };
    ctx.ordinary_create_from_constructor_payload(
        cc.this(),
        PayloadPtr::new(crate::JS_CLASS_INTL_LOCALE, data),
    )
    .map(JSValue::from)
}

fn apply_locale_options(
    ctx: &mut ScopedContext,
    mut data: LocaleData,
    obj: crate::object::Object,
) -> Result<LocaleData, i32> {
    data.raw = None;

    // Spec read order: language, script, region, variants, then the keywords
    // calendar, collation, hourCycle, caseFirst, numeric, numberingSystem.
    if let Some(s) = get_string_option(ctx, &obj, "language", &[])? {
        let b = s.as_bytes();
        // unicode_language_subtag: alpha{2,3} | 5*8alphanum starting with alpha.
        let valid = ((b.len() == 2 || b.len() == 3) && b.iter().all(|c| c.is_ascii_alphabetic()))
            || ((5..=8).contains(&b.len())
                && b[0].is_ascii_alphabetic()
                && b.iter().all(|c| c.is_ascii_alphanumeric()));
        if !valid {
            return Err(ctx.throw_range_error("Invalid language option"));
        }
        if let Ok(l) = s.to_ascii_lowercase().parse() {
            data.locale.id.language = l;
        }
    }
    if let Some(s) = get_string_option(ctx, &obj, "script", &[])? {
        if s.len() != 4 || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(ctx.throw_range_error("Invalid script option"));
        }
        if let Ok(sc) = s.to_ascii_lowercase().parse() {
            data.locale.id.script = Some(sc);
        }
    }
    if let Some(s) = get_string_option(ctx, &obj, "region", &[])? {
        let ok = (s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()))
            || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()));
        if !ok {
            return Err(ctx.throw_range_error("Invalid region option"));
        }
        let canon: String = if s.len() == 3 {
            NUMERIC_REGION_ALIAS
                .iter()
                .find(|(n, _)| *n == s)
                .map(|(_, a)| a.to_string())
                .unwrap_or_else(|| s.clone())
        } else {
            s.to_uppercase()
        };
        if let Ok(r) = canon.parse() {
            data.locale.id.region = Some(r);
        }
    }
    if let Some(s) = get_string_option(ctx, &obj, "variants", &[])? {
        // Replace all variant subtags; each must be 5-8 alphanumerics or four
        // characters starting with a digit.
        let lowered = s.to_ascii_lowercase();
        for v in lowered.split('-') {
            let b = v.as_bytes();
            let ok = ((5..=8).contains(&b.len()) && b.iter().all(|c| c.is_ascii_alphanumeric()))
                || (b.len() == 4 && b[0].is_ascii_digit());
            if !ok {
                return Err(ctx.throw_range_error("Invalid variants option"));
            }
        }
        // Parse through a synthetic tag so ICU4X normalizes/sorts the variants.
        match format!("und-{}", lowered).parse::<icu::locale::LanguageIdentifier>() {
            Ok(mut li) => std::mem::swap(&mut data.locale.id.variants, &mut li.variants),
            Err(_) => return Err(ctx.throw_range_error("Invalid variants option")),
        }
    }

    // Unicode extension keywords: per ECMA-402, Locale option values are
    // validated against the BCP-47 `type` grammar (availability filtering is
    // left to the individual constructors).
    if let Some(s) = get_string_option(ctx, &obj, "calendar", &[])? {
        if !super::number_format::is_valid_bcp47_type(&s) {
            return Err(ctx.throw_range_error("Invalid calendar"));
        }
        let canon = super::common::canonicalize_calendar_id(&s);
        set_unicode_keyword(&mut data.locale, "ca", canon)?;
    }
    if let Some(s) = get_string_option(ctx, &obj, "collation", &[])? {
        if !super::number_format::is_valid_bcp47_type(&s) {
            return Err(ctx.throw_range_error("Invalid collation"));
        }
        set_unicode_keyword(&mut data.locale, "co", &s)?;
    }
    if let Some(s) = get_string_option(ctx, &obj, "hourCycle", &["h11", "h12", "h23", "h24"])? {
        set_unicode_keyword(&mut data.locale, "hc", &s)?;
    }
    if let Some(s) = get_string_option(ctx, &obj, "caseFirst", &["upper", "lower", "false"])? {
        set_unicode_keyword(&mut data.locale, "kf", &s)?;
    }
    let numeric = obj.get_property_str(ctx, "numeric")?;
    if !numeric.is_undefined() {
        // ToBoolean (no ToString); `true` serializes as a key-only keyword.
        let b = numeric.to_bool()?;
        set_unicode_keyword(&mut data.locale, "kn", if b { "" } else { "false" })?;
    }
    if let Some(s) = get_string_option(ctx, &obj, "numberingSystem", &[])? {
        if !super::number_format::is_valid_bcp47_type(&s) {
            return Err(ctx.throw_range_error("Invalid numberingSystem"));
        }
        set_unicode_keyword(&mut data.locale, "nu", &s)?;
    }
    // firstDayOfWeek option (Intl.Locale-info)
    let fdw_val = obj.get_property_str(ctx, "firstDayOfWeek")?;
    if !fdw_val.is_undefined() {
        let fdw = process_first_day_option(ctx, fdw_val)?;
        // WeekdayToString: "true" -> key-only fw (empty value), other strings/numbers -> value.
        // For the [[FirstDayOfWeek]] slot/getter, only canonical day strings are exposed.
        match fdw.as_deref() {
            Some("") => {
                data.first_day_of_week = None;
                set_unicode_keyword(&mut data.locale, "fw", "").ok();
            }
            Some(s) => {
                data.first_day_of_week = canonical_first_day_name(s).map(|x| x.to_string());
                set_unicode_keyword(&mut data.locale, "fw", s).ok();
            }
            None => {}
        }
    }

    Ok(data)
}

/// Set a Unicode extension keyword on the locale (e.g. `ca` -> `-u-ca-...`).
/// An empty `value` marks a key-only keyword (`-u-kn`).
fn set_unicode_keyword(locale: &mut IcuLocale, key: &str, value: &str) -> Result<(), i32> {
    use icu::locale::extensions::unicode::{Key, Value};
    let val = Value::try_from_str(value).map_err(|_| -1)?;
    match key.parse::<Key>() {
        Ok(k) => {
            locale.extensions.unicode.keywords.set(k, val);
            Ok(())
        }
        Err(_) => Err(-1),
    }
}

fn process_first_day_option(ctx: &mut ScopedContext, v: JSValue) -> Result<Option<String>, i32> {
    // GetOption with type "string" for general values, but numbers/booleans have special handling.
    if v.is_number() {
        let n = v.to_number(ctx)?.to_f64();
        if !n.is_finite() {
            return Err(ctx.throw_range_error("Invalid firstDayOfWeek option"));
        }
        let i = n.trunc() as i64;
        return Ok(Some(match i {
            0 | 7 => "sun".to_string(),
            1 => "mon".to_string(),
            2 => "tue".to_string(),
            3 => "wed".to_string(),
            4 => "thu".to_string(),
            5 => "fri".to_string(),
            6 => "sat".to_string(),
            _ => return Err(ctx.throw_range_error("Invalid firstDayOfWeek option")),
        }));
    }
    if v.is_bool() {
        return Ok(Some(if v.to_bool()? {
            String::new()
        } else {
            "false".to_string()
        }));
    }
    let s = to_utf8_string(ctx, v)?;
    // WeekdayToString mappings for numeric strings and day names
    let mapped = match s.as_str() {
        "1" => "mon",
        "2" => "tue",
        "3" => "wed",
        "4" => "thu",
        "5" => "fri",
        "6" => "sat",
        "7" | "0" => "sun",
        "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun" => return Ok(Some(s)),
        "true" => return Ok(Some(String::new())),
        _ => {
            // must be a valid Unicode extension type value: 3*8alphanum *("-" 3*8alphanum)
            if !is_unicode_type_value(&s) {
                return Err(ctx.throw_range_error("Invalid firstDayOfWeek option"));
            }
            return Ok(Some(s.to_ascii_lowercase()));
        }
    };
    Ok(Some(mapped.to_string()))
}

fn is_unicode_type_value(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    for part in s.split('-') {
        let b = part.as_bytes();
        if b.len() < 3 || b.len() > 8 || !b.iter().all(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

fn canonical_first_day_name(s: &str) -> Option<&str> {
    match s {
        "mon" => Some("mon"),
        "tue" => Some("tue"),
        "wed" => Some("wed"),
        "thu" => Some("thu"),
        "fri" => Some("fri"),
        "sat" => Some("sat"),
        "sun" => Some("sun"),
        _ => None,
    }
}

fn first_day_from_locale(l: &IcuLocale) -> Option<String> {
    let v = super::common::locale_extension_raw(l, "fw")?;
    // getter exposes only canonical weekday names; others (e.g. "false", custom types) -> undefined
    canonical_first_day_name(&v).map(|s| s.to_string())
}

fn first_day_to_number(s: &str) -> i32 {
    match s {
        "mon" => 1,
        "tue" => 2,
        "wed" => 3,
        "thu" => 4,
        "fri" => 5,
        "sat" => 6,
        "sun" => 7,
        _ => 1,
    }
}

fn locale_this(ctx: &mut ScopedContext, cc: CallContext) -> Result<LocaleData, i32> {
    let this_obj = cc
        .this()
        .as_object()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    let this = this_obj
        .payload_intl_locale()
        .ok_or_else(|| ctx.throw_type_error("not a Locale"))?;
    Ok(LocaleData {
        locale: this.locale.clone(),
        raw: this.raw.clone(),
        first_day_of_week: this.first_day_of_week.clone(),
    })
}

fn js_locale_get_calendars(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    let mut cals = calendars_of_locale(&this.locale);
    if cals.is_empty() {
        cals.push("gregory".to_string());
    }
    let out: Vec<JSValue> = cals
        .into_iter()
        .map(|s| make_str(ctx, s.into_bytes()))
        .collect::<Result<_, _>>()?;
    values_to_array(ctx, out)
}

fn js_locale_get_collations(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    // If a collation is explicitly specified via the locale's co extension, return it.
    if let Some(co) = super::common::locale_extension_raw(&this.locale, "co") {
        if !co.is_empty() {
            let v = make_str(ctx, co.into_bytes())?;
            return values_to_array(ctx, vec![v]);
        }
    }
    let cols = collations_of_locale(&this.locale);
    let out: Vec<JSValue> = cols
        .into_iter()
        .map(|s| make_str(ctx, s.into_bytes()))
        .collect::<Result<_, _>>()?;
    values_to_array(ctx, out)
}

fn js_locale_get_hour_cycles(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    let hcs = hour_cycles_of_locale(&this.locale);
    let out: Vec<JSValue> = hcs
        .into_iter()
        .map(|s| make_str(ctx, s.into_bytes()))
        .collect::<Result<_, _>>()?;
    values_to_array(ctx, out)
}

fn js_locale_get_numbering_systems(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    let nss = numbering_systems_of_locale(&this.locale);
    let out: Vec<JSValue> = nss
        .into_iter()
        .map(|s| make_str(ctx, s.into_bytes()))
        .collect::<Result<_, _>>()?;
    values_to_array(ctx, out)
}

fn js_locale_get_time_zones(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    // TimeZonesOfLocale: if no region subtag in the locale, return undefined.
    if this.locale.id.region.is_none() {
        return Ok(JSValue::UNDEFINED);
    }
    let region = region_for_locale(&this.locale);
    let Some(region) = region else {
        return Ok(JSValue::UNDEFINED);
    };
    let tzs = time_zones_of_region(&region);
    let out: Vec<JSValue> = tzs
        .into_iter()
        .map(|s| make_str(ctx, s.into_bytes()))
        .collect::<Result<_, _>>()?;
    values_to_array(ctx, out)
}

fn js_locale_get_text_info(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    let dir = text_direction_of_locale(&this.locale);
    let mut o = ctx.create_base_object()?;
    let dir_v = make_str(ctx, dir.as_bytes().to_vec())?;
    o.define_property_value_str(ctx, "direction", dir_v, JS_PROP_C_W_E)?;
    Ok(o.into())
}

fn js_locale_get_week_info(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = locale_this(ctx, cc)?;
    let (first_day, weekend) = week_info_of_locale(&this.locale, this.first_day_of_week.as_deref());
    let mut o = ctx.create_base_object()?;
    o.define_property_value_str(ctx, "firstDay", JSValue::from(first_day), JS_PROP_C_W_E)?;
    let we: Vec<JSValue> = weekend.into_iter().map(JSValue::from).collect();
    let we_arr = values_to_array(ctx, we)?;
    o.define_property_value_str(ctx, "weekend", we_arr, JS_PROP_C_W_E)?;
    Ok(o.into())
}

fn region_for_locale(locale: &IcuLocale) -> Option<String> {
    if let Some(r) = locale.id.region {
        return Some(r.to_string());
    }
    let mut id = locale.id.clone();
    icu::locale::LocaleExpander::new_extended().maximize(&mut id);
    id.region.map(|r| r.to_string())
}

fn calendars_of_locale(locale: &IcuLocale) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(ca) = super::common::locale_extension_raw(locale, "ca") {
        if !ca.is_empty() {
            out.push(ca);
        }
    }
    let region = preferred_region(locale);
    for c in calendars_for_region(region.as_deref()) {
        if !out.iter().any(|x| x == c) {
            out.push(c.to_string());
        }
    }
    if out.is_empty() {
        out.push("gregory".to_string());
    }
    out
}

fn preferred_region(locale: &IcuLocale) -> Option<String> {
    if let Some(rg) = super::common::locale_extension_raw(locale, "rg") {
        if rg.len() == 6 {
            let head = &rg[..2];
            if head.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(head.to_uppercase());
            }
        }
        if rg.len() == 7 {
            let head = &rg[..3];
            if head.chars().all(|c| c.is_ascii_digit()) {
                return Some(head.to_string());
            }
        }
    }
    if let Some(r) = locale.id.region {
        return Some(r.to_string());
    }
    if let Some(sd) = super::common::locale_extension_raw(locale, "sd") {
        if sd.len() >= 2 {
            let head = &sd[..2];
            if head.chars().all(|c| c.is_ascii_alphabetic()) {
                return Some(head.to_uppercase());
            }
            if sd.len() >= 3 {
                let head = &sd[..3];
                if head.chars().all(|c| c.is_ascii_digit()) {
                    return Some(head.to_string());
                }
            }
        }
    }
    let mut id = locale.id.clone();
    icu::locale::LocaleExpander::new_extended().maximize(&mut id);
    id.region
        .map(|r| r.to_string())
        .or_else(|| Some("001".to_string()))
}

fn calendars_for_region(region: Option<&str>) -> Vec<&'static str> {
    match region.unwrap_or("001") {
        "TH" => vec!["buddhist", "gregory"],
        "JP" => vec!["gregory", "japanese"],
        "CN" | "TW" | "HK" | "MO" => vec!["gregory", "chinese"],
        "KR" | "KP" => vec!["gregory", "dangi"],
        "IR" | "AF" => vec![
            "persian",
            "gregory",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        "SA" => vec!["islamic-umalqura", "gregory", "islamic", "islamic-rgsa"],
        "IN" => vec!["gregory", "indian"],
        "IL" => vec![
            "gregory",
            "hebrew",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
            "islamic-umalqura",
        ],
        "ET" => vec!["gregory", "ethiopic", "ethioaa", "islamic", "islamic-tbla"],
        "IQ" | "SY" | "JO" | "LB" | "PS" | "YE" => vec![
            "gregory",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
            "islamic-umalqura",
        ],
        "EG" | "DZ" | "MA" | "TN" | "LY" | "SD" => vec![
            "gregory",
            "coptic",
            "islamic",
            "islamic-civil",
            "islamic-tbla",
        ],
        _ => vec!["gregory"],
    }
}

fn collations_of_locale(locale: &IcuLocale) -> Vec<String> {
    let lang = locale.id.language.to_string();
    let mut out: Vec<String> = match lang.as_str() {
        "de" => vec!["emoji".into(), "eor".into(), "phonebk".into()],
        "es" => vec!["emoji".into(), "eor".into(), "trad".into()],
        "sv" => vec!["emoji".into(), "eor".into(), "reformed".into()],
        "zh" => vec![
            "emoji".into(),
            "eor".into(),
            "pinyin".into(),
            "stroke".into(),
            "unihan".into(),
            "zhuyin".into(),
        ],
        "ja" => vec!["emoji".into(), "eor".into(), "unihan".into()],
        "ko" => vec![
            "emoji".into(),
            "eor".into(),
            "searchjl".into(),
            "unihan".into(),
        ],
        "ar" => vec!["compat".into(), "emoji".into(), "eor".into()],
        "da" | "nb" | "no" | "nn" => vec!["emoji".into(), "eor".into()],
        "hi" => vec!["direct".into(), "emoji".into(), "eor".into()],
        "he" | "iw" => vec!["emoji".into(), "eor".into()],
        "tr" => vec!["emoji".into(), "eor".into()],
        "si" => vec!["dict".into(), "emoji".into(), "eor".into()],
        "fi" => vec!["emoji".into(), "eor".into(), "trad".into()],
        "lt" => vec!["emoji".into(), "eor".into()],
        "hu" => vec!["emoji".into(), "eor".into()],
        "bn" => vec!["emoji".into(), "eor".into(), "trad".into()],
        _ => vec!["emoji".into(), "eor".into()],
    };
    out.sort();
    out.dedup();
    out
}

fn hour_cycles_of_locale(locale: &IcuLocale) -> Vec<String> {
    if let Some(hc) = super::common::locale_extension_raw(locale, "hc") {
        if matches!(hc.as_str(), "h11" | "h12" | "h23" | "h24") {
            return vec![hc];
        }
    }
    let lang = locale.id.language.to_string();
    let region = preferred_region(locale).unwrap_or_default();
    // language+region preferences (partial, CLDR-driven)
    match (lang.as_str(), region.as_str()) {
        ("fr", "CA") => return vec!["h23".into(), "h12".into()],
        ("en", "CA") => return vec!["h12".into(), "h23".into()],
        ("en", "001") => return vec!["h12".into()],
        ("de", "001") => return vec!["h23".into()],
        ("fr", "001") => return vec!["h23".into()],
        ("ar", "001") => return vec!["h12".into()],
        ("ar", "SY") => return vec!["h12".into()],
        ("ku", "SY") => return vec!["h24".into(), "h12".into()],
        ("en", "GB") => return vec!["h23".into(), "h12".into()],
        _ => {}
    }
    match region.as_str() {
        "US" | "CA" | "AU" | "NZ" | "PH" | "CO" | "EG" | "IN" | "SA" | "AE" | "PK" | "BD"
        | "JO" | "MY" | "SG" | "HK" | "MX" | "NI" | "HN" | "SV" | "PA" | "PR" | "IE" => {
            vec!["h12".into()]
        }
        "JP" | "KR" | "TW" => vec!["h12".into(), "h23".into()],
        "GB" => vec!["h23".into(), "h12".into()],
        "001" => vec!["h23".into()],
        _ => vec!["h23".into()],
    }
}

fn numbering_systems_of_locale(locale: &IcuLocale) -> Vec<String> {
    if let Some(nu) = super::common::locale_extension_raw(locale, "nu") {
        if !nu.is_empty() {
            return vec![nu];
        }
    }
    let lang = locale.id.language.to_string();
    match lang.as_str() {
        "ar" => vec!["arab".into()],
        "fa" => vec!["arabext".into()],
        "bn" => vec!["beng".into()],
        "my" => vec!["mymr".into()],
        "hi" | "mr" | "ne" => vec!["deva".into()],
        "pa" => vec!["guru".into()],
        "ta" => vec!["tamldec".into()],
        _ => vec!["latn".into()],
    }
}

fn time_zones_of_region(region: &str) -> Vec<String> {
    use super::tz_table::IANA_TIME_ZONES;
    let mut out: Vec<String> = match region {
        "US" => vec![
            "America/Adak",
            "America/Anchorage",
            "America/Boise",
            "America/Chicago",
            "America/Denver",
            "America/Detroit",
            "America/Indiana/Indianapolis",
            "America/Indiana/Knox",
            "America/Indiana/Marengo",
            "America/Indiana/Petersburg",
            "America/Indiana/Tell_City",
            "America/Indiana/Vevay",
            "America/Indiana/Vincennes",
            "America/Indiana/Winamac",
            "America/Juneau",
            "America/Kentucky/Louisville",
            "America/Kentucky/Monticello",
            "America/Los_Angeles",
            "America/Menominee",
            "America/Metlakatla",
            "America/New_York",
            "America/Nome",
            "America/North_Dakota/Beulah",
            "America/North_Dakota/Center",
            "America/North_Dakota/New_Salem",
            "America/Phoenix",
            "America/Sitka",
            "America/Yakutat",
            "Pacific/Honolulu",
        ],
        "GB" => vec!["Europe/London"],
        "DE" => vec!["Europe/Berlin", "Europe/Busingen"],
        "FR" => vec!["Europe/Paris"],
        "JP" => vec!["Asia/Tokyo"],
        "CN" => vec!["Asia/Shanghai", "Asia/Urumqi"],
        "IN" => vec!["Asia/Kolkata", "Asia/Calcutta"],
        "AU" => vec![
            "Antarctica/Macquarie",
            "Australia/Adelaide",
            "Australia/Brisbane",
            "Australia/Broken_Hill",
            "Australia/Darwin",
            "Australia/Eucla",
            "Australia/Hobart",
            "Australia/Lindeman",
            "Australia/Lord_Howe",
            "Australia/Melbourne",
            "Australia/Perth",
            "Australia/Sydney",
        ],
        "CA" => vec![
            "America/Atikokan",
            "America/Blanc-Sablon",
            "America/Cambridge_Bay",
            "America/Creston",
            "America/Dawson",
            "America/Dawson_Creek",
            "America/Edmonton",
            "America/Fort_Nelson",
            "America/Glace_Bay",
            "America/Goose_Bay",
            "America/Halifax",
            "America/Inuvik",
            "America/Iqaluit",
            "America/Moncton",
            "America/Rankin_Inlet",
            "America/Regina",
            "America/Resolute",
            "America/St_Johns",
            "America/Swift_Current",
            "America/Toronto",
            "America/Vancouver",
            "America/Whitehorse",
            "America/Winnipeg",
        ],
        "RU" => vec![
            "Asia/Anadyr",
            "Asia/Barnaul",
            "Asia/Chita",
            "Asia/Irkutsk",
            "Asia/Kamchatka",
            "Asia/Khandyga",
            "Asia/Krasnoyarsk",
            "Asia/Magadan",
            "Asia/Novokuznetsk",
            "Asia/Novosibirsk",
            "Asia/Omsk",
            "Asia/Sakhalin",
            "Asia/Srednekolymsk",
            "Asia/Tomsk",
            "Asia/Ust-Nera",
            "Asia/Vladivostok",
            "Asia/Yakutsk",
            "Asia/Yekaterinburg",
            "Europe/Astrakhan",
            "Europe/Kaliningrad",
            "Europe/Kirov",
            "Europe/Moscow",
            "Europe/Samara",
            "Europe/Saratov",
            "Europe/Simferopol",
            "Europe/Ulyanovsk",
            "Europe/Volgograd",
        ],
        "BR" => vec![
            "America/Araguaina",
            "America/Bahia",
            "America/Belem",
            "America/Boa_Vista",
            "America/Campo_Grande",
            "America/Cuiaba",
            "America/Eirunepe",
            "America/Fortaleza",
            "America/Maceio",
            "America/Manaus",
            "America/Noronha",
            "America/Porto_Velho",
            "America/Recife",
            "America/Rio_Branco",
            "America/Santarem",
            "America/Sao_Paulo",
        ],
        "AR" => vec![
            "America/Argentina/Buenos_Aires",
            "America/Argentina/Catamarca",
            "America/Argentina/Cordoba",
            "America/Argentina/Jujuy",
            "America/Argentina/La_Rioja",
            "America/Argentina/Mendoza",
            "America/Argentina/Rio_Gallegos",
            "America/Argentina/Salta",
            "America/Argentina/San_Juan",
            "America/Argentina/San_Luis",
            "America/Argentina/Tucuman",
            "America/Argentina/Ushuaia",
        ],
        "MX" => vec![
            "America/Bahia_Banderas",
            "America/Cancun",
            "America/Chihuahua",
            "America/Hermosillo",
            "America/Matamoros",
            "America/Mazatlan",
            "America/Merida",
            "America/Mexico_City",
            "America/Monterrey",
            "America/Ojinaga",
            "America/Tijuana",
        ],
        "NZ" => vec!["Pacific/Auckland", "Pacific/Chatham"],
        "ES" => vec!["Africa/Ceuta", "Atlantic/Canary", "Europe/Madrid"],
        "PT" => vec!["Atlantic/Azores", "Atlantic/Madeira", "Europe/Lisbon"],
        "IT" => vec!["Europe/Rome"],
        "NL" => vec!["Europe/Amsterdam"],
        "SE" => vec!["Europe/Stockholm"],
        "NO" => vec!["Europe/Oslo"],
        "DK" => vec!["Europe/Copenhagen"],
        "FI" => vec!["Europe/Helsinki"],
        "PL" => vec!["Europe/Warsaw"],
        "CH" => vec!["Europe/Zurich"],
        "AT" => vec!["Europe/Vienna"],
        "BE" => vec!["Europe/Brussels"],
        "IE" => vec!["Europe/Dublin"],
        "GR" => vec!["Europe/Athens"],
        "TR" => vec!["Europe/Istanbul"],
        "IL" => vec!["Asia/Jerusalem"],
        "SA" => vec!["Asia/Riyadh"],
        "AE" => vec!["Asia/Dubai"],
        "IR" => vec!["Asia/Tehran"],
        "TH" => vec!["Asia/Bangkok"],
        "VN" => vec!["Asia/Ho_Chi_Minh", "Asia/Saigon"],
        "ID" => vec![
            "Asia/Jakarta",
            "Asia/Jayapura",
            "Asia/Makassar",
            "Asia/Pontianak",
        ],
        "PH" => vec!["Asia/Manila"],
        "KR" => vec!["Asia/Seoul"],
        "KP" => vec!["Asia/Pyongyang"],
        "TW" => vec!["Asia/Taipei"],
        "HK" => vec!["Asia/Hong_Kong"],
        "SG" => vec!["Asia/Singapore"],
        "ZA" => vec!["Africa/Johannesburg"],
        "EG" => vec!["Africa/Cairo"],
        "KE" => vec!["Africa/Nairobi"],
        "NG" => vec!["Africa/Lagos"],
        "MA" => vec!["Africa/Casablanca"],
        "CL" => vec!["America/Punta_Arenas", "America/Santiago", "Pacific/Easter"],
        "CO" => vec!["America/Bogota"],
        "PE" => vec!["America/Lima"],
        "VE" => vec!["America/Caracas"],
        "UA" => vec![
            "Europe/Kyiv",
            "Europe/Kiev",
            "Europe/Simferopol",
            "Europe/Uzhgorod",
            "Europe/Zaporozhye",
        ],
        _ => vec![],
    }
    .into_iter()
    .map(|s| s.to_string())
    .collect();
    out.retain(|z| IANA_TIME_ZONES.binary_search(&z.as_str()).is_ok());
    out.sort();
    out.dedup();
    out
}

fn text_direction_of_locale(locale: &IcuLocale) -> String {
    use icu::locale::{Direction, LocaleDirectionality};
    let ld = LocaleDirectionality::new_common();
    match ld.get(&locale.id) {
        Some(Direction::RightToLeft) => "rtl".to_string(),
        _ => "ltr".to_string(),
    }
}

fn week_info_of_locale(locale: &IcuLocale, first_day_override: Option<&str>) -> (i32, Vec<i32>) {
    use icu::calendar::week::WeekInformation;
    let prefs = icu::calendar::preferences::WeekPreferences::from(locale);
    let (first, mut weekend_days) = if let Ok(info) = WeekInformation::try_new(prefs) {
        let first = if let Some(f) = first_day_override {
            first_day_to_number(f)
        } else {
            weekday_to_number(info.first_weekday)
        };
        let we: Vec<i32> = info.weekend().map(weekday_to_number).collect();
        (first, we)
    } else {
        (
            first_day_override.map(first_day_to_number).unwrap_or(1),
            vec![6, 7],
        )
    };
    weekend_days.sort();
    weekend_days.dedup();
    (first, weekend_days)
}

fn weekday_to_number(w: icu::calendar::types::Weekday) -> i32 {
    use icu::calendar::types::Weekday;
    match w {
        Weekday::Monday => 1,
        Weekday::Tuesday => 2,
        Weekday::Wednesday => 3,
        Weekday::Thursday => 4,
        Weekday::Friday => 5,
        Weekday::Saturday => 6,
        Weekday::Sunday => 7,
    }
}
