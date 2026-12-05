//! Naive (timezone-less) timestamps with microsecond resolution, matching the `datetime` values the
//! Python code works with (`strptime`, `fromisoformat`, `isoformat`, `str()`).

use anyhow::{anyhow, bail, Result};

/// Microseconds since 1970-01-01T00:00:00 (naive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ts(pub i64);

const US: i64 = 1_000_000;

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn dim(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap(y) {
                29
            } else {
                28
            }
        }
    }
}

impl Ts {
    pub fn from_parts(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, us: i64) -> Result<Ts> {
        if !(1..=9999).contains(&y)
            || !(1..=12).contains(&mo)
            || d < 1
            || d > dim(y, mo)
            || !(0..24).contains(&h)
            || !(0..60).contains(&mi)
            || !(0..60).contains(&s)
        {
            bail!("invalid date/time");
        }
        Ok(Ts(((days_from_civil(y, mo, d) * 24 + h) * 60 + mi)
            * 60
            * US
            + s * US
            + us))
    }

    pub fn now() -> Ts {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ts(d.as_micros() as i64)
    }

    pub fn minus_minutes(self, m: i64) -> Ts {
        Ts(self.0 - m * 60 * US)
    }

    fn parts(self) -> (i64, i64, i64, i64, i64, i64, i64) {
        let days = self.0.div_euclid(86_400 * US);
        let rem = self.0.rem_euclid(86_400 * US);
        let (y, m, d) = civil_from_days(days);
        (
            y,
            m,
            d,
            rem / (3600 * US),
            rem / (60 * US) % 60,
            rem / US % 60,
            rem % US,
        )
    }

    /// Python `datetime.isoformat()` (`sep` is `T`) or `str(datetime)` (`sep` is a space).
    pub fn format(self, sep: char) -> String {
        let (y, mo, d, h, mi, s, us) = self.parts();
        let mut out = format!("{y:04}-{mo:02}-{d:02}{sep}{h:02}:{mi:02}:{s:02}");
        if us != 0 {
            out += &format!(".{us:06}");
        }
        out
    }
    pub fn iso(self) -> String {
        self.format('T')
    }
    pub fn py_str(self) -> String {
        self.format(' ')
    }

    /// Python `datetime.strptime(s, fmt)` for the three formats the project uses.
    pub fn strptime(s: &str, fmt: &str) -> Result<Ts> {
        let b = s.as_bytes();
        let num = |i: usize, n: usize| -> Result<i64> {
            let part = s.get(i..i + n).ok_or_else(|| anyhow!("short"))?;
            if !part.bytes().all(|c| c.is_ascii_digit()) {
                bail!("not digits");
            }
            Ok(part.parse()?)
        };
        let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
        let sep = *b.get(10).ok_or_else(|| anyhow!("short"))?;
        let want_sep = if fmt.contains('T') { b'T' } else { b' ' };
        if b[4] != b'-'
            || b[7] != b'-'
            || sep != want_sep
            || b.get(13) != Some(&b':')
            || b.get(16) != Some(&b':')
        {
            bail!("format mismatch");
        }
        let (h, mi, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
        let rest = &s[19..];
        let us = if fmt.contains("%f") {
            let rest = rest
                .strip_prefix('.')
                .ok_or_else(|| anyhow!("no fraction"))?;
            let digits = if fmt.ends_with('Z') {
                rest.strip_suffix('Z').ok_or_else(|| anyhow!("no Z"))?
            } else {
                rest
            };
            if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|c| c.is_ascii_digit())
            {
                bail!("bad fraction");
            }
            format!("{digits:0<6}").parse::<i64>()?
        } else {
            if !rest.is_empty() {
                bail!("trailing data");
            }
            0
        };
        Ts::from_parts(y, mo, d, h, mi, sec, us)
    }

    /// Python 3.12 `datetime.fromisoformat` for `YYYY-MM-DD[(T| )HH[:MM[:SS[.f]]]][Z|+HH:MM]`;
    /// aware values are converted to naive UTC (the Python code would raise when it later compared
    /// aware with naive timestamps).
    pub fn from_iso(s: &str) -> Result<Ts> {
        let s = s.trim();
        let (body, offset_min) =
            if let Some(b) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
                (b, 0)
            } else if s.len() > 6
                && matches!(s.as_bytes()[s.len() - 6], b'+' | b'-')
                && s.as_bytes()[s.len() - 3] == b':'
            {
                let (b, off) = s.split_at(s.len() - 6);
                let sign = if off.starts_with('-') { -1 } else { 1 };
                let hh: i64 = off[1..3].parse()?;
                let mm: i64 = off[4..6].parse()?;
                (b, sign * (hh * 60 + mm))
            } else {
                (s, 0)
            };
        let num = |t: &str| -> Result<i64> {
            if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) {
                bail!("bad number");
            }
            Ok(t.parse()?)
        };
        let (date, time) = match body.find(['T', ' ']) {
            Some(i) => (&body[..i], Some(&body[i + 1..])),
            None => (body, None),
        };
        let mut dp = date.split('-');
        let (y, m, d) = (
            num(dp.next().unwrap_or(""))?,
            num(dp.next().unwrap_or(""))?,
            num(dp.next().unwrap_or(""))?,
        );
        if date.len() != 10 || dp.next().is_some() {
            bail!("invalid isoformat string");
        }
        let (mut h, mut mi, mut sec, mut us) = (0, 0, 0, 0);
        if let Some(t) = time {
            let (hms, frac) = match t.split_once('.') {
                Some((a, b)) => (a, Some(b)),
                None => (t, None),
            };
            let mut tp = hms.split(':');
            h = num(tp.next().unwrap_or(""))?;
            if let Some(x) = tp.next() {
                mi = num(x)?;
            }
            if let Some(x) = tp.next() {
                sec = num(x)?;
            }
            if let Some(f) = frac {
                if f.is_empty() || f.len() > 6 || !f.bytes().all(|c| c.is_ascii_digit()) {
                    bail!("bad fraction");
                }
                us = format!("{f:0<6}").parse()?;
            }
        }
        let ts = Ts::from_parts(y, m, d, h, mi, sec, us)?;
        Ok(Ts(ts.0 - offset_min * 60 * US))
    }
}
