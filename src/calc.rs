//! Instant inline math calculator, unit converter, and live WinHTTP currency converter.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_APP_RATES_READY: u32 = 0x8000 + 106;

#[derive(Debug, Clone)]
pub struct CalcAnswer {
    pub display_value: String,
    pub copy_value: String,
    pub subtitle: String,
}

#[derive(Clone)]
struct RatesStore {
    usd_rates: HashMap<String, f64>,
    last_updated_unix: u64,
    is_live: bool,
    persist_to_disk: bool,
}

impl RatesStore {
    fn with_defaults(persist_to_disk: bool) -> Self {
        let mut m = HashMap::with_capacity(48);
        let defaults: &[(&str, f64)] = &[
            ("USD", 1.0),
            ("PHP", 58.25),
            ("EUR", 0.92),
            ("GBP", 0.79),
            ("JPY", 154.0),
            ("KRW", 1380.0),
            ("SGD", 1.34),
            ("AUD", 1.53),
            ("CAD", 1.39),
            ("CNY", 7.24),
            ("HKD", 7.78),
            ("TWD", 32.4),
            ("INR", 84.4),
            ("MYR", 4.44),
            ("THB", 34.5),
            ("IDR", 15850.0),
            ("VND", 25400.0),
            ("CHF", 0.88),
            ("NZD", 1.69),
            ("AED", 3.6725),
            ("SAR", 3.75),
            ("MXN", 20.3),
            ("BRL", 5.8),
            ("ZAR", 18.1),
            ("SEK", 10.9),
            ("NOK", 11.0),
            ("DKK", 6.89),
            ("PLN", 4.09),
            ("TRY", 34.5),
            ("ILS", 3.73),
            ("CZK", 23.9),
            ("HUF", 386.0),
            ("CLP", 975.0),
            ("COP", 4400.0),
            ("PEN", 3.78),
            ("ARS", 1005.0),
            ("PKR", 278.0),
            ("BDT", 119.5),
            ("LKR", 292.0),
            ("EGP", 49.5),
            ("NGN", 1660.0),
        ];
        for &(code, val) in defaults {
            m.insert(code.to_string(), val);
        }
        Self {
            usd_rates: m,
            last_updated_unix: 0,
            is_live: false,
            persist_to_disk,
        }
    }

    fn load_disk_into(&mut self) {
        let Some(path) = rates_file_path() else {
            return;
        };
        let Ok(txt) = fs::read_to_string(path) else {
            return;
        };
        let mut parsed_ts = 0u64;
        let mut any = false;
        for line in txt.lines() {
            let trimmed = line.trim();
            if let Some(ts_s) = trimmed.strip_prefix("TS|") {
                if let Ok(ts) = ts_s.parse::<u64>() {
                    parsed_ts = ts;
                }
            } else if let Some((code, val_s)) = trimmed.split_once('|') {
                if let Ok(val) = val_s.parse::<f64>() {
                    if val > 0.0 && val.is_finite() {
                        self.usd_rates.insert(code.to_uppercase(), val);
                        any = true;
                    }
                }
            }
        }
        if any && parsed_ts > 0 {
            self.last_updated_unix = parsed_ts;
            self.is_live = true;
        }
    }

    fn save_disk(&self) {
        if !self.persist_to_disk {
            return;
        }
        let Some(path) = rates_file_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut out = format!("TS|{}\n", self.last_updated_unix);
        for (k, v) in &self.usd_rates {
            out.push_str(k);
            out.push('|');
            out.push_str(&v.to_string());
            out.push('\n');
        }
        let tmp = path.with_extension("txt.tmp");
        if fs::write(&tmp, out).is_ok() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&tmp, &path);
        }
    }
}

#[derive(Clone)]
pub struct SharedRates {
    inner: Arc<RwLock<RatesStore>>,
    fetching: Arc<AtomicBool>,
}

impl SharedRates {
    pub fn new(load_disk_cache: bool) -> Self {
        let mut store = RatesStore::with_defaults(load_disk_cache);
        if load_disk_cache {
            store.load_disk_into();
        }
        Self {
            inner: Arc::new(RwLock::new(store)),
            fetching: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn refresh_async(&self, hwnd: HWND) {
        let now = now_unix_secs();
        {
            let guard = self.inner.read().unwrap();
            if guard.is_live && now.saturating_sub(guard.last_updated_unix) < 3600 {
                return;
            }
        }
        if self
            .fetching
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let inner = self.inner.clone();
        let fetching = self.fetching.clone();
        let hwnd_raw = hwnd.0 as usize;

        let _ = thread::Builder::new()
            .name("altsearch-rates".into())
            .spawn(move || {
                let fetched = fetch_https_text(w!("open.er-api.com"), w!("/v6/latest/USD"))
                    .and_then(|body| {
                        let m = parse_rates_json(&body);
                        if m.len() >= 10 {
                            Some(m)
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        fetch_https_text(w!("api.frankfurter.app"), w!("/latest?from=USD")).and_then(
                            |body| {
                                let m = parse_rates_json(&body);
                                if m.len() >= 5 {
                                    Some(m)
                                } else {
                                    None
                                }
                            },
                        )
                    });

                if let Some(new_rates) = fetched {
                    {
                        let mut guard = inner.write().unwrap();
                        guard.usd_rates.insert("USD".to_string(), 1.0);
                        for (k, v) in new_rates {
                            guard.usd_rates.insert(k, v);
                        }
                        guard.last_updated_unix = now_unix_secs();
                        guard.is_live = true;
                        guard.save_disk();
                    }
                    if hwnd_raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                HWND(hwnd_raw as *mut c_void),
                                WM_APP_RATES_READY,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
                fetching.store(false, Ordering::Release);
            });
    }
}

fn fetch_https_text(host: PCWSTR, path: PCWSTR) -> Option<String> {
    unsafe {
        let session = WinHttpOpen(
            w!("AltSearch/1.0"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return None;
        }
        let _ = WinHttpSetTimeouts(session, 3000, 3000, 3000, 4000);

        let connect = WinHttpConnect(session, host, INTERNET_DEFAULT_HTTPS_PORT, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return None;
        }

        let request = WinHttpOpenRequest(
            connect,
            w!("GET"),
            path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return None;
        }

        let mut body = Vec::new();
        let ok = WinHttpSendRequest(request, None, None, 0, 0, 0).is_ok()
            && WinHttpReceiveResponse(request, std::ptr::null_mut()).is_ok();
        if ok {
            let mut buf = [0u8; 4096];
            loop {
                let mut read = 0u32;
                if WinHttpReadData(
                    request,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                )
                .is_err()
                    || read == 0
                {
                    break;
                }
                body.extend_from_slice(&buf[..read as usize]);
                if body.len() > 256 * 1024 {
                    break;
                }
            }
        }

        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);

        if ok && !body.is_empty() {
            String::from_utf8(body).ok()
        } else {
            None
        }
    }
}

/// Extracts `"CODE": number` pairs from a JSON `"rates": { ... }` object without external deps.
pub fn parse_rates_json(json: &str) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    let Some(rates_pos) = json.find("\"rates\"") else {
        return out;
    };
    let after = &json[rates_pos + 7..];
    let Some(brace_open) = after.find('{') else {
        return out;
    };
    let obj_slice = &after[brace_open + 1..];
    let Some(brace_close) = obj_slice.find('}') else {
        return out;
    };
    let inner = &obj_slice[..brace_close];

    for pair in inner.split(',') {
        let Some((k_part, v_part)) = pair.split_once(':') else {
            continue;
        };
        let code = k_part.trim().trim_matches('"').trim().to_ascii_uppercase();
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
            continue;
        }
        if let Ok(val) = v_part.trim().parse::<f64>() {
            if val > 0.0 && val.is_finite() {
                out.insert(code, val);
            }
        }
    }
    out
}

/// Evaluates an inline calculation, unit conversion, or currency conversion if `query` expresses one.
pub fn evaluate(
    query: &str,
    rates: &SharedRates,
    hwnd_for_refresh: Option<HWND>,
) -> Option<CalcAnswer> {
    let raw = query.trim();
    if raw.is_empty() {
        return None;
    }
    let forced = raw.starts_with('=');
    let expr = raw.trim_start_matches('=').trim();
    if expr.is_empty() {
        return None;
    }

    if let Some(conv) = try_eval_conversion(expr, rates, hwnd_for_refresh) {
        return Some(conv);
    }

    try_eval_math(expr, forced)
}

fn canonical_currency(tok: &str) -> Option<(&'static str, &'static str)> {
    match tok {
        "usd" | "dollar" | "dollars" | "$" => Some(("USD", "$")),
        "php" | "peso" | "pesos" | "₱" => Some(("PHP", "₱")),
        "eur" | "euro" | "euros" | "€" => Some(("EUR", "€")),
        "gbp" | "pound" | "pounds" | "£" => Some(("GBP", "£")),
        "jpy" | "yen" | "¥" => Some(("JPY", "¥")),
        "krw" | "won" | "₩" => Some(("KRW", "₩")),
        "sgd" => Some(("SGD", "S$")),
        "aud" => Some(("AUD", "A$")),
        "cad" => Some(("CAD", "C$")),
        "cny" | "rmb" | "yuan" => Some(("CNY", "CN¥")),
        "hkd" => Some(("HKD", "HK$")),
        "twd" | "ntd" => Some(("TWD", "NT$")),
        "inr" | "rupee" | "rupees" | "₹" => Some(("INR", "₹")),
        "myr" | "ringgit" => Some(("MYR", "RM")),
        "thb" | "baht" => Some(("THB", "฿")),
        "idr" | "rupiah" => Some(("IDR", "Rp")),
        "vnd" | "dong" => Some(("VND", "₫")),
        "chf" | "franc" | "francs" => Some(("CHF", "CHF")),
        "nzd" => Some(("NZD", "NZ$")),
        "aed" | "dirham" | "dirhams" => Some(("AED", "AED")),
        "sar" | "riyal" | "riyals" => Some(("SAR", "SAR")),
        "mxn" => Some(("MXN", "MX$")),
        "brl" => Some(("BRL", "R$")),
        "zar" => Some(("ZAR", "R")),
        "sek" => Some(("SEK", "SEK")),
        "nok" => Some(("NOK", "NOK")),
        "dkk" => Some(("DKK", "DKK")),
        "pln" => Some(("PLN", "PLN")),
        "try" | "lira" => Some(("TRY", "₺")),
        "ils" => Some(("ILS", "₪")),
        "czk" => Some(("CZK", "CZK")),
        "huf" => Some(("HUF", "HUF")),
        "clp" => Some(("CLP", "CLP")),
        "cop" => Some(("COP", "COP")),
        "pen" => Some(("PEN", "S/")),
        "ars" => Some(("ARS", "ARS")),
        "pkr" => Some(("PKR", "PKR")),
        "bdt" => Some(("BDT", "৳")),
        "lkr" => Some(("LKR", "LKR")),
        "egp" => Some(("EGP", "EGP")),
        "ngn" => Some(("NGN", "₦")),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    Data,
    Length,
    Mass,
    Temp,
    Time,
    Speed,
    Area,
    Volume,
}

#[derive(Clone, Copy)]
struct UnitSpec {
    kind: UnitKind,
    factor_to_base: f64,
    label: &'static str,
}

fn lookup_unit(tok: &str) -> Option<UnitSpec> {
    let (kind, factor, label) = match tok {
        // Data (base = Bytes, decimal SI + IEC binary supported explicitly)
        "b" | "byte" | "bytes" => (UnitKind::Data, 1.0, "B"),
        "kb" => (UnitKind::Data, 1_000.0, "KB"),
        "mb" => (UnitKind::Data, 1_000_000.0, "MB"),
        "gb" => (UnitKind::Data, 1_000_000_000.0, "GB"),
        "tb" => (UnitKind::Data, 1_000_000_000_000.0, "TB"),
        "pb" => (UnitKind::Data, 1_000_000_000_000_000.0, "PB"),
        "kib" => (UnitKind::Data, 1024.0, "KiB"),
        "mib" => (UnitKind::Data, 1_048_576.0, "MiB"),
        "gib" => (UnitKind::Data, 1_073_741_824.0, "GiB"),
        "tib" => (UnitKind::Data, 1_099_511_627_776.0, "TiB"),

        // Length (base = meters)
        "mm" | "millimeter" | "millimeters" => (UnitKind::Length, 0.001, "mm"),
        "cm" | "centimeter" | "centimeters" => (UnitKind::Length, 0.01, "cm"),
        "m" | "meter" | "meters" | "metre" | "metres" => (UnitKind::Length, 1.0, "m"),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => {
            (UnitKind::Length, 1000.0, "km")
        }
        "in" | "inch" | "inches" => (UnitKind::Length, 0.0254, "in"),
        "ft" | "foot" | "feet" => (UnitKind::Length, 0.3048, "ft"),
        "yd" | "yard" | "yards" => (UnitKind::Length, 0.9144, "yd"),
        "mi" | "mile" | "miles" => (UnitKind::Length, 1609.344, "mi"),

        // Mass (base = grams)
        "mg" | "milligram" | "milligrams" => (UnitKind::Mass, 0.001, "mg"),
        "g" | "gram" | "grams" => (UnitKind::Mass, 1.0, "g"),
        "kg" | "kilo" | "kilos" | "kilogram" | "kilograms" => (UnitKind::Mass, 1000.0, "kg"),
        "oz" | "ounce" | "ounces" => (UnitKind::Mass, 28.349523125, "oz"),
        "lb" | "lbs" | "pound" | "pounds" => (UnitKind::Mass, 453.59237, "lbs"),
        "ton" | "tons" | "tonne" | "tonnes" => (UnitKind::Mass, 1_000_000.0, "tons"),

        // Temperature (handled specially using labels C/F/K)
        "c" | "°c" | "celsius" | "centigrade" => (UnitKind::Temp, 1.0, "°C"),
        "f" | "°f" | "fahrenheit" => (UnitKind::Temp, 1.0, "°F"),
        "k" | "kelvin" => (UnitKind::Temp, 1.0, "K"),

        // Time (base = seconds)
        "ms" | "millisecond" | "milliseconds" => (UnitKind::Time, 0.001, "ms"),
        "s" | "sec" | "secs" | "second" | "seconds" => (UnitKind::Time, 1.0, "s"),
        "min" | "mins" | "minute" | "minutes" => (UnitKind::Time, 60.0, "min"),
        "h" | "hr" | "hrs" | "hour" | "hours" => (UnitKind::Time, 3600.0, "hr"),
        "d" | "day" | "days" => (UnitKind::Time, 86400.0, "days"),
        "wk" | "wks" | "week" | "weeks" => (UnitKind::Time, 604800.0, "weeks"),
        "yr" | "yrs" | "year" | "years" => (UnitKind::Time, 31_557_600.0, "years"),

        // Speed (base = m/s)
        "mps" | "m/s" => (UnitKind::Speed, 1.0, "m/s"),
        "kph" | "kmh" | "km/h" => (UnitKind::Speed, 1000.0 / 3600.0, "km/h"),
        "mph" => (UnitKind::Speed, 1609.344 / 3600.0, "mph"),
        "knot" | "knots" | "kt" => (UnitKind::Speed, 1852.0 / 3600.0, "knots"),

        // Area (base = sqm)
        "sqm" | "m2" => (UnitKind::Area, 1.0, "m²"),
        "sqft" | "ft2" => (UnitKind::Area, 0.09290304, "ft²"),
        "sqkm" | "km2" => (UnitKind::Area, 1_000_000.0, "km²"),
        "acre" | "acres" => (UnitKind::Area, 4046.8564224, "acres"),
        "ha" | "hectare" | "hectares" => (UnitKind::Area, 10_000.0, "ha"),

        // Volume (base = liters)
        "ml" | "milliliter" | "milliliters" => (UnitKind::Volume, 0.001, "ml"),
        "l" | "liter" | "liters" | "litre" | "litres" => (UnitKind::Volume, 1.0, "L"),
        "gal" | "gallon" | "gallons" => (UnitKind::Volume, 3.785411784, "gal"),
        "cup" | "cups" => (UnitKind::Volume, 0.2365882365, "cups"),
        "floz" => (UnitKind::Volume, 0.0295735295625, "fl oz"),
        "pt" | "pint" | "pints" => (UnitKind::Volume, 0.473176473, "pt"),
        "qt" | "quart" | "quarts" => (UnitKind::Volume, 0.946352946, "qt"),

        _ => return None,
    };
    Some(UnitSpec {
        kind,
        factor_to_base: factor,
        label,
    })
}

fn split_amount_and_from(lhs: &str) -> Option<(f64, String)> {
    let s = lhs.trim();
    if s.is_empty() {
        return None;
    }

    // Check currency symbol prefix like "$100", "₱5000", "€50", "£20", "¥1000"
    let first_ch = s.chars().next()?;
    let prefix_sym = match first_ch {
        '$' | '₱' | '€' | '£' | '¥' | '₩' | '₹' => Some(first_ch),
        _ => None,
    };
    let rest = if prefix_sym.is_some() {
        s[first_ch.len_utf8()..].trim()
    } else {
        s
    };

    // Extract leading numeric token
    let mut num_end = 0usize;
    for (idx, ch) in rest.char_indices() {
        if ch.is_ascii_digit() || matches!(ch, '.' | ',' | '+' | '-') && (idx == 0 || ch != '+') {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if num_end == 0 {
        return None;
    }
    let num_str = rest[..num_end].replace(',', "");
    let amount: f64 = num_str.parse().ok()?;
    if !amount.is_finite() {
        return None;
    }

    let unit_tail = rest[num_end..].trim().to_lowercase();
    let from = if !unit_tail.is_empty() {
        unit_tail
    } else if let Some(sym) = prefix_sym {
        sym.to_string()
    } else {
        return None;
    };

    Some((amount, from))
}

fn try_eval_conversion(
    expr: &str,
    rates: &SharedRates,
    hwnd_for_refresh: Option<HWND>,
) -> Option<CalcAnswer> {
    let lower = expr.to_lowercase();
    let (lhs, rhs) = [" to ", " in ", " into ", " = "]
        .iter()
        .find_map(|sep| lower.split_once(sep))?;

    let (amount, from_tok) = split_amount_and_from(lhs)?;
    let to_tok = rhs.trim();
    if to_tok.is_empty() {
        return None;
    }

    // 1. Try currency conversion first when both resolve as currencies
    if let (Some((from_code, _)), Some((to_code, to_sym))) =
        (canonical_currency(&from_tok), canonical_currency(to_tok))
    {
        if let Some(hwnd) = hwnd_for_refresh {
            rates.refresh_async(hwnd);
        }
        let guard = rates.inner.read().unwrap();
        let from_rate = *guard.usd_rates.get(from_code)?;
        let to_rate = *guard.usd_rates.get(to_code)?;
        if from_rate <= 0.0 || to_rate <= 0.0 {
            return None;
        }
        let unit_rate = to_rate / from_rate;
        let result = amount * unit_rate;
        let formatted_res = format_currency_value(result, to_code);
        let copy_value = format_decimal_clean(result, 4);
        let rate_str = format_decimal_clean(unit_rate, 4);
        let status_tag = if guard.is_live { "Live" } else { "Offline est." };

        return Some(CalcAnswer {
            display_value: format!("{} {} ({})", to_sym, formatted_res, to_code),
            copy_value,
            subtitle: format!(
                "{} {} to {} · 1 {} = {} {} ({}) · Click or Enter to copy",
                format_number_commas(amount),
                from_code,
                to_code,
                from_code,
                rate_str,
                to_code,
                status_tag
            ),
        });
    }

    // 2. Unit conversion
    let u_from = lookup_unit(&from_tok)?;
    let u_to = lookup_unit(to_tok)?;
    if u_from.kind != u_to.kind {
        return None;
    }

    let converted = if u_from.kind == UnitKind::Temp {
        let celsius = match u_from.label {
            "°C" => amount,
            "°F" => (amount - 32.0) * 5.0 / 9.0,
            "K" => amount - 273.15,
            _ => return None,
        };
        match u_to.label {
            "°C" => celsius,
            "°F" => celsius * 9.0 / 5.0 + 32.0,
            "K" => celsius + 273.15,
            _ => return None,
        }
    } else {
        (amount * u_from.factor_to_base) / u_to.factor_to_base
    };

    let formatted = format_number_commas(converted);
    let copy_value = format_decimal_clean(converted, 8);
    Some(CalcAnswer {
        display_value: format!("{} {}", formatted, u_to.label),
        copy_value,
        subtitle: format!(
            "{} {} = {} {} · Click or Enter to copy",
            format_number_commas(amount),
            u_from.label,
            formatted,
            u_to.label
        ),
    })
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Ident(String),
    Plus,
    Minus,
    Mul,
    Div,
    Mod,
    Pow,
    Percent,
    LParen,
    RParen,
}

fn tokenize_math(s: &str) -> Option<(Vec<Tok>, bool)> {
    let mut toks = Vec::new();
    let mut has_op_or_fn = false;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() || ch == ',' {
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) {
            let start = i;
            let mut seen_dot = ch == '.';
            i += 1;
            while i < chars.len() {
                let c = chars[i];
                if c.is_ascii_digit() || c == ',' {
                    i += 1;
                } else if c == '.' && !seen_dot {
                    seen_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            let num_str: String = chars[start..i].iter().filter(|&&c| c != ',').collect();
            let v: f64 = num_str.parse().ok()?;
            toks.push(Tok::Num(v));
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let low = ident.to_lowercase();
            // Treat standalone 'x' or 'x' right after a number/')' as multiply
            if low == "x"
                && matches!(toks.last(), Some(Tok::Num(_)) | Some(Tok::RParen))
            {
                toks.push(Tok::Mul);
                has_op_or_fn = true;
            } else {
                toks.push(Tok::Ident(low));
            }
            continue;
        }
        match ch {
            '+' => {
                toks.push(Tok::Plus);
                has_op_or_fn = true;
                i += 1;
            }
            '-' | '−' => {
                toks.push(Tok::Minus);
                has_op_or_fn = true;
                i += 1;
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    toks.push(Tok::Pow);
                    i += 2;
                } else {
                    toks.push(Tok::Mul);
                    i += 1;
                }
                has_op_or_fn = true;
            }
            '×' => {
                toks.push(Tok::Mul);
                has_op_or_fn = true;
                i += 1;
            }
            '/' | '÷' => {
                toks.push(Tok::Div);
                has_op_or_fn = true;
                i += 1;
            }
            '^' => {
                toks.push(Tok::Pow);
                has_op_or_fn = true;
                i += 1;
            }
            '%' => {
                if matches!(toks.last(), Some(Tok::Num(_)) | Some(Tok::RParen)) {
                    // Distinguish "15% of 2400" / "2400 + 12%" vs "10 % 3"
                    if i + 1 < chars.len()
                        && (chars[i + 1].is_ascii_digit()
                            || (chars[i + 1].is_whitespace()
                                && s[s.char_indices().nth(i + 1).map_or(s.len(), |(p, _)| p)..]
                                    .trim_start()
                                    .chars()
                                    .next()
                                    .is_some_and(|c| c.is_ascii_digit() || c == '(')))
                    {
                        toks.push(Tok::Mod);
                        has_op_or_fn = true;
                    } else {
                        toks.push(Tok::Percent);
                    }
                } else {
                    return None;
                }
                i += 1;
            }
            '(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            _ => return None,
        }
    }

    Some((toks, has_op_or_fn))
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    used_fn: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut lhs = self.parse_term()?;
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Plus => {
                    self.pos += 1;
                    let (rhs, is_pct) = self.parse_term_pct()?;
                    if is_pct {
                        lhs += lhs * (rhs / 100.0);
                    } else {
                        lhs += rhs;
                    }
                }
                Tok::Minus => {
                    self.pos += 1;
                    let (rhs, is_pct) = self.parse_term_pct()?;
                    if is_pct {
                        lhs -= lhs * (rhs / 100.0);
                    } else {
                        lhs -= rhs;
                    }
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_term_pct(&mut self) -> Option<(f64, bool)> {
        let start = self.pos;
        if let (Some(Tok::Num(n)), Some(Tok::Percent)) = (self.toks.get(start), self.toks.get(start + 1)) {
            let next_after = self.toks.get(start + 2);
            if !matches!(next_after, Some(Tok::Ident(w)) if w == "of")
                && !matches!(next_after, Some(Tok::Mul | Tok::Div | Tok::Pow | Tok::Mod))
            {
                self.pos = start + 2;
                return Some((*n, true));
            }
        }
        let val = self.parse_term()?;
        Some((val, false))
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut lhs = self.parse_power()?;
        loop {
            match self.peek() {
                Some(Tok::Mul) => {
                    self.pos += 1;
                    lhs *= self.parse_power()?;
                }
                Some(Tok::Div) => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
                Some(Tok::Mod) => {
                    self.pos += 1;
                    let rhs = self.parse_power()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs %= rhs;
                }
                // Implicit multiplication: e.g., 2(3+4) or 2pi
                Some(Tok::LParen) | Some(Tok::Ident(_)) => {
                    lhs *= self.parse_power()?;
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_unary()?;
        if matches!(self.peek(), Some(Tok::Pow)) {
            self.pos += 1;
            let exp = self.parse_power()?;
            let res = base.powf(exp);
            if !res.is_finite() {
                return None;
            }
            return Some(res);
        }
        Some(base)
    }

    fn parse_unary(&mut self) -> Option<f64> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                Some(-self.parse_unary()?)
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        match self.peek()?.clone() {
            Tok::Num(n) => {
                self.pos += 1;
                if matches!(self.peek(), Some(Tok::Percent)) {
                    self.pos += 1;
                    if matches!(self.peek(), Some(Tok::Ident(w)) if w == "of") {
                        self.pos += 1;
                        self.used_fn = true;
                        let rhs = self.parse_term()?;
                        return Some((n / 100.0) * rhs);
                    }
                    return Some(n / 100.0);
                }
                Some(n)
            }
            Tok::LParen => {
                self.pos += 1;
                let v = self.parse_expr()?;
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    return None;
                }
                self.pos += 1;
                if matches!(self.peek(), Some(Tok::Percent)) {
                    self.pos += 1;
                    if matches!(self.peek(), Some(Tok::Ident(w)) if w == "of") {
                        self.pos += 1;
                        self.used_fn = true;
                        let rhs = self.parse_term()?;
                        return Some((v / 100.0) * rhs);
                    }
                    return Some(v / 100.0);
                }
                Some(v)
            }
            Tok::Ident(name) => {
                self.pos += 1;
                match name.as_str() {
                    "pi" => return Some(std::f64::consts::PI),
                    "e" => return Some(std::f64::consts::E),
                    _ => {}
                }
                if !matches!(self.peek(), Some(Tok::LParen)) {
                    return None;
                }
                self.pos += 1;
                let arg = self.parse_expr()?;
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    return None;
                }
                self.pos += 1;
                self.used_fn = true;
                let out = match name.as_str() {
                    "sqrt" => arg.sqrt(),
                    "abs" => arg.abs(),
                    "round" => arg.round(),
                    "floor" => arg.floor(),
                    "ceil" => arg.ceil(),
                    "sin" => arg.sin(),
                    "cos" => arg.cos(),
                    "tan" => arg.tan(),
                    "log" | "log10" => arg.log10(),
                    "ln" => arg.ln(),
                    _ => return None,
                };
                if out.is_finite() {
                    Some(out)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

fn try_eval_math(expr: &str, forced: bool) -> Option<CalcAnswer> {
    let (toks, has_op) = tokenize_math(expr)?;
    if toks.is_empty() {
        return None;
    }

    let mut parser = Parser {
        toks: &toks,
        pos: 0,
        used_fn: false,
    };
    let val = parser.parse_expr()?;
    if parser.pos != toks.len() || !val.is_finite() {
        return None;
    }
    if !forced && !has_op && !parser.used_fn {
        return None;
    }

    let display_value = format_number_commas(val);
    let copy_value = format_decimal_clean(val, 10);
    Some(CalcAnswer {
        display_value,
        copy_value,
        subtitle: format!("= {} · Click or Enter to copy result", expr),
    })
}

fn clean_float(v: f64, max_decimals: usize) -> f64 {
    let snapped = if v.abs() < 1e-12 { 0.0 } else { v };
    let factor = 10f64.powi(max_decimals.min(10) as i32);
    let r = (snapped * factor).round() / factor;
    if r == -0.0 { 0.0 } else { r }
}

fn format_decimal_clean(v: f64, max_decimals: usize) -> String {
    let c = clean_float(v, max_decimals);
    let s = format!("{:.*}", max_decimals, c);
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed == "-0" || trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        s
    }
}

fn format_number_commas(v: f64) -> String {
    let raw = format_decimal_clean(v, 6);
    format_with_commas_str(&raw)
}

fn format_currency_value(v: f64, code: &str) -> String {
    let decimals = if matches!(code, "JPY" | "KRW" | "VND" | "IDR") {
        0
    } else {
        2
    };
    let c = clean_float(v, decimals);
    let s = format!("{:.*}", decimals, c);
    format_with_commas_str(&s)
}

fn format_with_commas_str(raw: &str) -> String {
    let (neg, body) = if let Some(rest) = raw.strip_prefix('-') {
        (true, rest)
    } else {
        (false, raw)
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (body, None),
    };
    let bytes = int_part.as_bytes();
    let mut out = String::with_capacity(raw.len() + int_part.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    if let Some(frac) = frac_part {
        if !frac.is_empty() {
            out.push('.');
            out.push_str(frac);
        }
    }
    out
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn rates_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let mut p = PathBuf::from(base);
    p.push("AltSearch");
    p.push("rates.txt");
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_calculator_handles_precedence_percentages_and_guards() {
        let rates = SharedRates::new(false);

        let r1 = evaluate("2450 * 0.12", &rates, None).unwrap();
        assert_eq!(r1.copy_value, "294");

        let r2 = evaluate("15% of 2400", &rates, None).unwrap();
        assert_eq!(r2.copy_value, "360");

        let r3 = evaluate("2,400 + 12%", &rates, None).unwrap();
        assert_eq!(r3.display_value, "2,688");

        let r4 = evaluate("sqrt(144) + 2^3", &rates, None).unwrap();
        assert_eq!(r4.copy_value, "20");

        let r5 = evaluate("0.1 + 0.2", &rates, None).unwrap();
        assert_eq!(r5.copy_value, "0.3");

        // Plain numbers without operator or leading '=' should not show calculator
        assert!(evaluate("2026", &rates, None).is_none());
        assert!(evaluate("=2026", &rates, None).is_some());
    }

    #[test]
    fn unit_and_currency_conversions_and_json_parser_work() {
        let rates = SharedRates::new(false);

        let temp = evaluate("72 f to c", &rates, None).unwrap();
        assert!(temp.copy_value.starts_with("22.222"));
        assert!(temp.display_value.contains("°C"));

        let data = evaluate("500 mb in gb", &rates, None).unwrap();
        assert_eq!(data.display_value, "0.5 GB");

        let dist = evaluate("10 km to miles", &rates, None).unwrap();
        assert!(dist.copy_value.starts_with("6.2137"));

        let cur = evaluate("100 usd to php", &rates, None).unwrap();
        assert!(cur.display_value.contains("PHP"));
        assert!(cur.display_value.contains('₱'));

        let sym_cur = evaluate("$50 in eur", &rates, None).unwrap();
        assert!(sym_cur.display_value.contains("EUR"));

        let sample_json = r#"{"result":"success","base_code":"USD","rates":{"USD":1,"PHP":58.45,"EUR":0.91,"JPY":153.2}}"#;
        let parsed = parse_rates_json(sample_json);
        assert_eq!(parsed.get("PHP").copied(), Some(58.45));
        assert_eq!(parsed.get("EUR").copied(), Some(0.91));
        assert_eq!(parsed.get("JPY").copied(), Some(153.2));
    }
}
