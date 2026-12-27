//! Data for the clock panel's calendar: month grids, the user's events from
//! Windows' calendar (when Beckon is allowed to read it) and the weather from
//! Open-Meteo for the city set in Settings.
//!
//! Events and weather are fetched on worker threads; the panel gets
//! `WM_BECKON_CAL` when something new arrived.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_BECKON_CAL: u32 = WM_APP + 61;

thread_local! {
    static OPTIONS: std::cell::RefCell<crate::config::ClockCfg> =
        std::cell::RefCell::new(crate::config::ClockCfg::default());
}

pub fn set_options(c: &crate::config::ClockCfg) {
    OPTIONS.with(|o| *o.borrow_mut() = c.clone());
}

pub fn options() -> crate::config::ClockCfg {
    OPTIONS.with(|o| o.borrow().clone())
}

// ---------- Dates ----------

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Civil date for days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((if m <= 2 { y + 1 } else { y }) as i32, m, d)
}

/// 0 = Monday … 6 = Sunday.
pub fn weekday(days: i64) -> u32 {
    ((days + 3).rem_euclid(7)) as u32
}

/// Today's local date.
pub fn today() -> (i32, u32, u32) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear as i32, t.wMonth as u32, t.wDay as u32)
}

/// The user's first day of the week: 0 = Monday … 6 = Sunday.
pub fn first_weekday() -> u32 {
    use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK};
    let mut buf = [0u16; 4];
    let n = unsafe {
        GetLocaleInfoEx(
            windows::core::PCWSTR::null(),
            LOCALE_IFIRSTDAYOFWEEK,
            Some(&mut buf),
        )
    };
    if n > 0 {
        let s = String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]);
        if let Ok(v) = s.trim().parse::<u32>() {
            return v.min(6);
        }
    }
    0
}

/// Local month and weekday names from Windows.
pub fn month_name(m: u32) -> String {
    locale_text(0x38 + m.clamp(1, 12) - 1, "") // LOCALE_SMONTHNAME1..12
}

/// Short weekday name, 0 = Monday.
pub fn day_short(d: u32) -> String {
    // LOCALE_SSHORTESTDAYNAME1 (0x60) is Monday.
    locale_text(0x60 + d.min(6), "")
}

fn locale_text(lctype: u32, fallback: &str) -> String {
    use windows::Win32::Globalization::GetLocaleInfoEx;
    let mut buf = [0u16; 64];
    let n = unsafe { GetLocaleInfoEx(windows::core::PCWSTR::null(), lctype, Some(&mut buf)) };
    if n > 1 {
        String::from_utf16_lossy(&buf[..n as usize - 1])
    } else {
        fallback.to_string()
    }
}

// ---------- Events ----------

#[derive(Clone, Debug)]
pub struct Event {
    /// Local date (days since 1970) and minutes after midnight.
    pub day: i64,
    pub minute: u32,
    pub all_day: bool,
    /// The last day of a longer event: when it ends, in minutes after midnight.
    pub until: Option<u32>,
    pub title: String,
}

/// The days (from `first` on, `count` of them) an event covers, each as (day,
/// minute, all day, until). `start` and `end` are local, in ticks since 1970.
fn days_of(
    start: i64,
    end: i64,
    all_day: bool,
    first: i64,
    count: i64,
) -> Vec<(i64, u32, bool, Option<u32>)> {
    let minute = |t: i64| (t.rem_euclid(TICKS_PER_DAY) / 600_000_000) as u32;
    let from = start.div_euclid(TICKS_PER_DAY);
    // An event that ends at midnight doesn't reach into that day.
    let to = (end - 1).div_euclid(TICKS_PER_DAY).max(from);
    (from.max(first)..=to.min(first + count - 1))
        .map(|d| {
            if all_day {
                (d, 0, true, None)
            } else if d == from {
                (d, minute(start), false, None)
            } else if d == to && minute(end) != 0 {
                (d, 0, false, Some(minute(end)))
            } else {
                (d, 0, true, None)
            }
        })
        .collect()
}

#[derive(Clone, Debug)]
pub enum Events {
    Loading,
    Ready(Vec<Event>),
    /// Not allowed or not available, with a short reason.
    Unavailable(String),
}

struct EventCache {
    month: (i32, u32),
    events: Events,
    at: Instant,
}

static EVENTS: Mutex<Option<EventCache>> = Mutex::new(None);

/// Events of the month (from cache, else starts a fetch and says Loading).
pub fn events(y: i32, m: u32, notify: HWND) -> Events {
    if let Ok(c) = EVENTS.lock() {
        if let Some(c) = c.as_ref() {
            if c.month == (y, m) && c.at.elapsed() < Duration::from_secs(300) {
                return c.events.clone();
            }
        }
    }
    if let Ok(mut c) = EVENTS.lock() {
        *c = Some(EventCache {
            month: (y, m),
            events: Events::Loading,
            at: Instant::now(),
        });
    }
    let notify = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("beckon-calendar".into())
        .spawn(move || {
            let ev = match fetch_events(y, m) {
                Ok(v) => Events::Ready(v),
                Err(e) => {
                    tracing::info!("calendar events not read: {e}");
                    Events::Unavailable(e)
                }
            };
            if let Ok(mut c) = EVENTS.lock() {
                if c.as_ref().is_some_and(|c| c.month == (y, m)) {
                    *c = Some(EventCache {
                        month: (y, m),
                        events: ev,
                        at: Instant::now(),
                    });
                }
            }
            post(notify);
        });
    Events::Loading
}

fn post(notify: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(crate::util::isize_to_hwnd(notify)),
            WM_BECKON_CAL,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// 100 ns ticks between 1601-01-01 and 1970-01-01.
const EPOCH_1601: i64 = 116_444_736_000_000_000;
const TICKS_PER_DAY: i64 = 864_000_000_000;

/// Local time zone offset in ticks (local = utc + offset) at the moment
/// `utc_ticks`, using the zone's daylight-saving rules for that date (not
/// today's, as FileTimeToLocalFileTime would: an event across a DST change
/// would show an hour off).
fn local_offset(utc_ticks: i64) -> i64 {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };
    let ft = FILETIME {
        dwLowDateTime: utc_ticks as u32,
        dwHighDateTime: (utc_ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let mut local_ft = FILETIME::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_ok()
            && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok()
            && SystemTimeToFileTime(&local, &mut local_ft).is_ok()
        {
            let l = ((local_ft.dwHighDateTime as i64) << 32) | local_ft.dwLowDateTime as i64;
            // SYSTEMTIME keeps whole milliseconds: compare with `utc_ticks` cut
            // the same way, or 10:00 could come back as 9:59.
            return l - (utc_ticks - utc_ticks.rem_euclid(10_000));
        }
    }
    0
}

/// Shown when Windows doesn't let Beckon read the calendar; clicking it opens
/// the privacy page where it can be allowed.
pub const ACCESS_OFF: &str = "Calendar access is off. Click to allow";

fn fetch_events(y: i32, m: u32) -> Result<Vec<Event>, String> {
    use windows::ApplicationModel::Appointments::{AppointmentManager, AppointmentStoreAccessType};
    use windows::Foundation::{DateTime, TimeSpan};
    if !crate::notify::has_identity() {
        return Err("needs Beckon's package setup".into());
    }
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    let store =
        AppointmentManager::RequestStoreAsync(AppointmentStoreAccessType::AllCalendarsReadOnly)
            .and_then(|op| op.join())
            .map_err(|e| {
                if e.code().is_ok() {
                    // No store and no error: Windows' calendar access is off for Beckon.
                    ACCESS_OFF.to_string()
                } else {
                    format!("calendar access: {}", e.message())
                }
            })?;
    // From the grid's first cell to its last (6 weeks), in UTC.
    let first = days_from_civil(y, m, 1) - 7;
    let local_start = EPOCH_1601 + first * TICKS_PER_DAY;
    let start = local_start - local_offset(local_start);
    let list = store
        .FindAppointmentsAsync(
            DateTime {
                universal_time: start,
            },
            TimeSpan {
                duration: 49 * TICKS_PER_DAY,
            },
        )
        .and_then(|op| op.join())
        .map_err(|e| format!("calendar read: {}", e.message()))?;
    let mut out = Vec::new();
    for a in list {
        let Ok(t) = a.StartTime() else { continue };
        let all_day = a.AllDay().unwrap_or(false);
        let raw = t.universal_time;
        let local = if all_day && (raw - EPOCH_1601).rem_euclid(TICKS_PER_DAY) == 0 {
            // Stored as the day's midnight itself (no time zone applied).
            raw
        } else if all_day {
            // Stored as local midnight in UTC: back to local, then to the
            // nearest midnight in case of a DST or zone mismatch.
            let l = raw + local_offset(raw);
            (l - EPOCH_1601 + TICKS_PER_DAY / 2).div_euclid(TICKS_PER_DAY) * TICKS_PER_DAY
                + EPOCH_1601
        } else {
            raw + local_offset(raw)
        };
        let length = a.Duration().map_or(0, |d| d.duration).max(0);
        let end = if all_day {
            // Whole days, also when the clocks change in between.
            local + (length + TICKS_PER_DAY / 2) / TICKS_PER_DAY * TICKS_PER_DAY
        } else {
            raw + length + local_offset(raw + length)
        };
        let title = a.Subject().map(|s| s.to_string_lossy()).unwrap_or_default();
        let days = days_of(local - EPOCH_1601, end - EPOCH_1601, all_day, first, 49);
        out.extend(days.into_iter().map(|(day, minute, all_day, until)| Event {
            day,
            minute,
            all_day,
            until,
            title: title.clone(),
        }));
    }
    out.sort_by_key(|e| (e.day, !e.all_day, e.minute));
    Ok(out)
}

// ---------- Weather ----------

#[derive(Clone, Debug)]
pub struct DayWeather {
    /// Local date, days since 1970.
    pub day: i64,
    pub code: u32,
    pub min: f32,
    pub max: f32,
}

#[derive(Clone, Debug)]
pub struct Weather {
    pub place: String,
    pub temp: f32,
    pub code: u32,
    pub days: Vec<DayWeather>,
}

struct WeatherCache {
    key: String,
    weather: Option<Result<Weather, String>>,
    at: Instant,
}

static WEATHER: Mutex<Option<WeatherCache>> = Mutex::new(None);

/// The weather for `city` (cached 30 minutes; fetches in the background).
/// None while loading or when no city is set.
pub fn weather(city: &str, fahrenheit: bool, notify: HWND) -> Option<Result<Weather, String>> {
    let city = city.trim();
    if city.is_empty() {
        return None;
    }
    let key = format!("{}|{fahrenheit}", city.to_lowercase());
    if let Ok(c) = WEATHER.lock() {
        if let Some(c) = c.as_ref() {
            let fresh = c.at.elapsed() < Duration::from_secs(30 * 60);
            if c.key == key && (fresh || c.weather.is_none()) {
                return c.weather.clone();
            }
        }
    }
    if let Ok(mut c) = WEATHER.lock() {
        *c = Some(WeatherCache {
            key: key.clone(),
            weather: None,
            at: Instant::now(),
        });
    }
    let city = city.to_string();
    let notify = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("beckon-weather".into())
        .spawn(move || {
            let w = fetch_weather(&city, fahrenheit);
            if let Err(e) = &w {
                tracing::info!("weather not read: {e}");
            }
            if let Ok(mut c) = WEATHER.lock() {
                if c.as_ref().is_some_and(|c| c.key == key) {
                    *c = Some(WeatherCache {
                        key,
                        weather: Some(w),
                        at: Instant::now(),
                    });
                }
            }
            post(notify);
        });
    None
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn fetch_weather(city: &str, fahrenheit: bool) -> Result<Weather, String> {
    // "Berlin" or "Berlin, DE": the part before a comma is the name.
    let name = city.split(',').next().unwrap_or(city).trim();
    let body = crate::update::https_get(
        &format!("/v1/search?name={}&count=5&format=json", encode(name)),
        "geocoding-api.open-meteo.com",
    )?;
    let geo: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let results = geo["results"].as_array().cloned().unwrap_or_default();
    // Prefer a result matching the country after the comma, if one was given.
    let want = city.split(',').nth(1).map(|c| c.trim().to_lowercase());
    let hit = results
        .iter()
        .find(|r| {
            want.as_ref().is_some_and(|w| {
                r["country_code"]
                    .as_str()
                    .is_some_and(|c| c.eq_ignore_ascii_case(w))
                    || r["country"]
                        .as_str()
                        .is_some_and(|c| c.to_lowercase() == *w)
                    || r["admin1"].as_str().is_some_and(|c| c.to_lowercase() == *w)
            })
        })
        .or(results.first())
        .ok_or_else(|| format!("no place called \"{name}\""))?;
    let (lat, lon) = (
        hit["latitude"].as_f64().unwrap_or(0.0),
        hit["longitude"].as_f64().unwrap_or(0.0),
    );
    let place = hit["name"].as_str().unwrap_or(name).to_string();
    let unit = if fahrenheit {
        "&temperature_unit=fahrenheit"
    } else {
        ""
    };
    let body = crate::update::https_get(
        &format!(
            "/v1/forecast?latitude={lat:.4}&longitude={lon:.4}&current=temperature_2m,weather_code&daily=weather_code,temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=5{unit}"
        ),
        "api.open-meteo.com",
    )?;
    let f: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let daily = &f["daily"];
    let dates = daily["time"].as_array().cloned().unwrap_or_default();
    let mut days = Vec::new();
    for (i, d) in dates.iter().enumerate() {
        let Some(s) = d.as_str() else { continue };
        let mut it = s.split('-').map(|p| p.parse::<u32>().unwrap_or(1));
        let (yy, mm, dd) = (
            it.next().unwrap_or(1970) as i32,
            it.next().unwrap_or(1),
            it.next().unwrap_or(1),
        );
        days.push(DayWeather {
            day: days_from_civil(yy, mm, dd),
            code: daily["weather_code"][i].as_u64().unwrap_or(0) as u32,
            min: daily["temperature_2m_min"][i].as_f64().unwrap_or(0.0) as f32,
            max: daily["temperature_2m_max"][i].as_f64().unwrap_or(0.0) as f32,
        });
    }
    Ok(Weather {
        place,
        temp: f["current"]["temperature_2m"].as_f64().unwrap_or(0.0) as f32,
        code: f["current"]["weather_code"].as_u64().unwrap_or(0) as u32,
        days,
    })
}

/// A Segoe Fluent glyph and a short description for a WMO weather code.
pub fn describe(code: u32) -> (char, &'static str) {
    const SUN: char = '\u{E706}';
    const CLOUD: char = '\u{E753}';
    match code {
        0 => (SUN, "Clear"),
        1 => (SUN, "Mostly clear"),
        2 => (CLOUD, "Partly cloudy"),
        3 => (CLOUD, "Cloudy"),
        45 | 48 => (CLOUD, "Fog"),
        51 | 53 | 55 | 56 | 57 => (CLOUD, "Drizzle"),
        61 | 63 | 65 | 66 | 67 | 80 | 81 | 82 => (CLOUD, "Rain"),
        71 | 73 | 75 | 77 | 85 | 86 => (CLOUD, "Snow"),
        95 | 96 | 99 => (CLOUD, "Thunderstorm"),
        _ => (CLOUD, "Cloudy"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_events_show_on_every_day() {
        let at = |day: i64, hour: i64| day * TICKS_PER_DAY + hour * (TICKS_PER_DAY / 24);
        // 22:00 to 10:00 two days later.
        assert_eq!(
            days_of(at(5, 22), at(7, 10), false, 0, 49),
            [
                (5, 1320, false, None),
                (6, 0, true, None),
                (7, 0, false, Some(600))
            ]
        );
        // Ending at midnight, or without a length: one day.
        assert_eq!(days_of(at(5, 22), at(6, 0), false, 0, 49).len(), 1);
        assert_eq!(days_of(at(5, 0), at(5, 0), false, 0, 49).len(), 1);
        // A long trip shows only on the days asked for.
        let trip = days_of(at(-10, 0), at(100, 0), true, 0, 49);
        assert_eq!((trip.len(), trip[0].0), (49, 0));
    }
}
