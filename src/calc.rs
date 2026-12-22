//! Answers typed into search: arithmetic ("12*(3+4)", "sqrt 2", "15% of 80")
//! and unit conversions ("5 km to mi", "70 f in c", "2 gb to mb").
//! No currency: that would need live rates.

/// An answer for `q`: (what was understood, the value to copy). None when the
/// query isn't a calculation (a plain number or a word isn't one).
pub fn answer(q: &str) -> Option<(String, String)> {
    let q = q.trim();
    if q.is_empty() || q.len() > 200 {
        return None;
    }
    if let Some(a) = convert(q) {
        return Some(a);
    }
    if let Some(a) = percent_of(q) {
        return Some(a);
    }
    let src = q.strip_prefix('=').unwrap_or(q);
    // Only something with an operator or function counts as a sum.
    let has_op = src.chars().enumerate().any(|(i, c)| {
        matches!(c, '+' | '*' | '/' | '^' | '×' | '÷' | '(' | '%' | '!') || (c == '-' && i > 0)
    }) || FUNCS
        .iter()
        .any(|(n, _)| src.to_ascii_lowercase().contains(n));
    if !has_op {
        return None;
    }
    let v = Parser::new(src).parse()?;
    if !v.is_finite() {
        return None;
    }
    Some((format!("{} =", src.trim()), fmt(v)))
}

/// Formats a number with up to 10 significant digits and no trailing zeros.
pub fn fmt(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    let mag = v.abs().log10().floor() as i32;
    if !(-6..15).contains(&mag) {
        let s = format!("{v:.9e}");
        // 1.230000000e5 -> 1.23e5
        if let Some((m, e)) = s.split_once('e') {
            let m = trim_zeros(m);
            return format!("{m}e{e}");
        }
        return s;
    }
    let decimals = (9 - mag).clamp(0, 12) as usize;
    trim_zeros(&format!("{v:.decimals$}"))
}

fn trim_zeros(s: &str) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s.to_string()
    }
}

// ---------- percent ----------

/// "15% of 80" -> 12.
fn percent_of(q: &str) -> Option<(String, String)> {
    let lower = q.to_ascii_lowercase();
    let (p, of) = lower.split_once("% of ")?;
    let p: f64 = Parser::new(p).parse()?;
    let of: f64 = Parser::new(of).parse()?;
    Some((format!("{} =", q.trim()), fmt(p / 100.0 * of)))
}

// ---------- arithmetic ----------

type Func = (&'static str, fn(f64) -> f64);

const FUNCS: &[Func] = &[
    ("sqrt", f64::sqrt),
    ("sin", |x| x.to_radians().sin()),
    ("cos", |x| x.to_radians().cos()),
    ("tan", |x| x.to_radians().tan()),
    ("asin", |x| x.asin().to_degrees()),
    ("acos", |x| x.acos().to_degrees()),
    ("atan", |x| x.atan().to_degrees()),
    ("log", f64::log10),
    ("ln", f64::ln),
    ("abs", f64::abs),
    ("round", f64::round),
    ("floor", f64::floor),
    ("ceil", f64::ceil),
];

struct Parser {
    s: Vec<char>,
    i: usize,
}

impl Parser {
    fn new(s: &str) -> Parser {
        Parser {
            s: s.chars()
                .filter(|c| !c.is_whitespace() && *c != '_')
                .collect(),
            i: 0,
        }
    }

    fn parse(mut self) -> Option<f64> {
        let v = self.sum()?;
        (self.i == self.s.len()).then_some(v)
    }

    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn sum(&mut self) -> Option<f64> {
        let mut v = self.product()?;
        loop {
            if self.eat('+') {
                v += self.product()?;
            } else if self.eat('-') {
                v -= self.product()?;
            } else {
                return Some(v);
            }
        }
    }

    fn product(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        loop {
            if self.eat('*') || self.eat('×') || self.eat('x') {
                v *= self.unary()?;
            } else if self.eat('/') || self.eat('÷') {
                v /= self.unary()?;
            } else if self.peek() == Some('%')
                && self
                    .s
                    .get(self.i + 1)
                    .is_some_and(|c| c.is_ascii_digit() || *c == '(')
            {
                self.i += 1;
                v %= self.unary()?;
            } else if matches!(self.peek(), Some('(')) {
                // 2(3+4)
                v *= self.unary()?;
            } else {
                return Some(v);
            }
        }
    }

    fn unary(&mut self) -> Option<f64> {
        if self.eat('-') {
            return Some(-self.unary()?);
        }
        if self.eat('+') {
            return self.unary();
        }
        self.power()
    }

    fn power(&mut self) -> Option<f64> {
        let base = self.atom()?;
        if self.eat('^') {
            let exp = self.unary()?; // right-associative
            return Some(base.powf(exp));
        }
        Some(base)
    }

    fn atom(&mut self) -> Option<f64> {
        let mut v = if self.eat('(') {
            let v = self.sum()?;
            self.eat(')'); // forgive a missing ")" at the end
            v
        } else if self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            let start = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                self.i += 1;
            }
            let name: String = self.s[start..self.i]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            match name.as_str() {
                "pi" | "π" => std::f64::consts::PI,
                "e" => std::f64::consts::E,
                _ => {
                    let f = FUNCS.iter().find(|(n, _)| *n == name)?.1;
                    f(self.unary()?)
                }
            }
        } else if self.eat('π') {
            std::f64::consts::PI
        } else {
            self.number()?
        };
        // Postfix: 5! and 50% (= 0.5).
        loop {
            if self.eat('!') {
                if !(0.0..=170.0).contains(&v) || v.fract() != 0.0 {
                    return None;
                }
                v = (1..=v as u64).map(|n| n as f64).product();
            } else if self.peek() == Some('%')
                && !self
                    .s
                    .get(self.i + 1)
                    .is_some_and(|c| c.is_ascii_digit() || *c == '(')
            {
                self.i += 1;
                v /= 100.0;
            } else {
                return Some(v);
            }
        }
    }

    fn number(&mut self) -> Option<f64> {
        let start = self.i;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_digit() || c == '.' || c == ',')
        {
            self.i += 1;
        }
        if self.i < self.s.len() && matches!(self.peek(), Some('e' | 'E')) {
            // 1e5, but not "e" the constant after a number like "2e" (rare).
            let save = self.i;
            self.i += 1;
            self.eat('-');
            let digits = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == digits {
                self.i = save;
            }
        }
        if self.i == start {
            return None;
        }
        let text: String = self.s[start..self.i].iter().collect();
        plain_number(&text)?.parse().ok()
    }
}

/// A typed number with a point for its decimals and no thousands separators.
/// A comma separates thousands where groups of three follow it ("1,000"), and
/// the decimals otherwise ("1,5", "1.234,5"). None if it can't be read.
fn plain_number(text: &str) -> Option<String> {
    let (num, exp) = text.split_at(text.find(['e', 'E']).unwrap_or(text.len()));
    let grouped = |s: &str, sep: char| {
        let mut parts = s.split(sep);
        let first = parts.next().unwrap_or("");
        let mut rest: Vec<&str> = parts.collect();
        let last = rest.pop();
        // The middle groups may be pairs (12,34,567).
        (1..=3).contains(&first.len())
            && !first.starts_with('0')
            && last.is_some_and(|g| g.len() == 3)
            && rest.iter().all(|g| (2..=3).contains(&g.len()))
    };
    let num = match num.rsplit_once(',') {
        None => num.to_string(),
        // Decimals after a comma, perhaps with points between the thousands.
        Some((whole, dec)) if !whole.contains(',') && !dec.contains('.') => {
            if grouped(num, ',') {
                num.replace(',', "")
            } else if !whole.contains('.') || grouped(whole, '.') {
                format!("{}.{dec}", whole.replace('.', ""))
            } else {
                return None;
            }
        }
        // Thousands after commas, perhaps with decimals after a point.
        Some(_) => {
            let (whole, dec) = num.split_once('.').unwrap_or((num, ""));
            if !grouped(whole, ',') || dec.contains(',') {
                return None;
            }
            format!("{}.{dec}", whole.replace(',', ""))
        }
    };
    Some(num + exp)
}

// ---------- units ----------

#[derive(Clone, Copy, PartialEq)]
enum Dim {
    Length,
    Mass,
    Volume,
    Area,
    Time,
    Speed,
    Data,
    Temp,
}

/// (names, dimension, factor to the base unit). Temperatures are handled apart.
const UNITS: &[(&[&str], Dim, f64)] = &[
    (
        &[
            "mm",
            "millimeter",
            "millimeters",
            "millimetre",
            "millimetres",
        ],
        Dim::Length,
        0.001,
    ),
    (
        &[
            "cm",
            "centimeter",
            "centimeters",
            "centimetre",
            "centimetres",
        ],
        Dim::Length,
        0.01,
    ),
    (
        &["m", "meter", "meters", "metre", "metres"],
        Dim::Length,
        1.0,
    ),
    (
        &["km", "kilometer", "kilometers", "kilometre", "kilometres"],
        Dim::Length,
        1000.0,
    ),
    (&["in", "inch", "inches", "\""], Dim::Length, 0.0254),
    (&["ft", "foot", "feet", "'"], Dim::Length, 0.3048),
    (&["yd", "yard", "yards"], Dim::Length, 0.9144),
    (&["mi", "mile", "miles"], Dim::Length, 1609.344),
    (
        &["nmi", "nautical mile", "nautical miles"],
        Dim::Length,
        1852.0,
    ),
    (&["mg", "milligram", "milligrams"], Dim::Mass, 0.001),
    (&["g", "gram", "grams"], Dim::Mass, 1.0),
    (
        &["kg", "kilogram", "kilograms", "kilo", "kilos"],
        Dim::Mass,
        1000.0,
    ),
    (
        &["t", "tonne", "tonnes", "ton", "tons"],
        Dim::Mass,
        1_000_000.0,
    ),
    (&["oz", "ounce", "ounces"], Dim::Mass, 28.349523125),
    (&["lb", "lbs", "pound", "pounds"], Dim::Mass, 453.59237),
    (&["st", "stone", "stones"], Dim::Mass, 6350.29318),
    (
        &[
            "ml",
            "milliliter",
            "milliliters",
            "millilitre",
            "millilitres",
        ],
        Dim::Volume,
        0.001,
    ),
    (
        &[
            "cl",
            "centiliter",
            "centiliters",
            "centilitre",
            "centilitres",
        ],
        Dim::Volume,
        0.01,
    ),
    (
        &["l", "liter", "liters", "litre", "litres"],
        Dim::Volume,
        1.0,
    ),
    (
        &["tsp", "teaspoon", "teaspoons"],
        Dim::Volume,
        0.00492892159375,
    ),
    (
        &["tbsp", "tablespoon", "tablespoons"],
        Dim::Volume,
        0.01478676478125,
    ),
    (
        &["floz", "fl oz", "fluid ounce", "fluid ounces"],
        Dim::Volume,
        0.0295735295625,
    ),
    (&["cup", "cups"], Dim::Volume, 0.2365882365),
    (&["pt", "pint", "pints"], Dim::Volume, 0.473176473),
    (&["qt", "quart", "quarts"], Dim::Volume, 0.946352946),
    (&["gal", "gallon", "gallons"], Dim::Volume, 3.785411784),
    (
        &["m2", "m²", "sqm", "square meter", "square meters"],
        Dim::Area,
        1.0,
    ),
    (
        &["km2", "km²", "square kilometer", "square kilometers"],
        Dim::Area,
        1_000_000.0,
    ),
    (
        &["ft2", "ft²", "sqft", "square foot", "square feet"],
        Dim::Area,
        0.09290304,
    ),
    (&["ha", "hectare", "hectares"], Dim::Area, 10_000.0),
    (&["acre", "acres"], Dim::Area, 4046.8564224),
    (&["ms", "millisecond", "milliseconds"], Dim::Time, 0.001),
    (&["s", "sec", "secs", "second", "seconds"], Dim::Time, 1.0),
    (&["min", "mins", "minute", "minutes"], Dim::Time, 60.0),
    (&["h", "hr", "hrs", "hour", "hours"], Dim::Time, 3600.0),
    (&["d", "day", "days"], Dim::Time, 86_400.0),
    (&["wk", "week", "weeks"], Dim::Time, 604_800.0),
    (&["yr", "year", "years"], Dim::Time, 31_557_600.0),
    (&["m/s", "mps"], Dim::Speed, 1.0),
    (&["km/h", "kmh", "kph"], Dim::Speed, 1.0 / 3.6),
    (&["mph"], Dim::Speed, 0.44704),
    (&["kn", "knot", "knots"], Dim::Speed, 0.514444444),
    (&["b", "byte", "bytes"], Dim::Data, 1.0),
    (&["bit", "bits"], Dim::Data, 0.125),
    (&["kb", "kilobyte", "kilobytes"], Dim::Data, 1e3),
    (&["mb", "megabyte", "megabytes"], Dim::Data, 1e6),
    (&["gb", "gigabyte", "gigabytes"], Dim::Data, 1e9),
    (&["tb", "terabyte", "terabytes"], Dim::Data, 1e12),
    (&["kib", "kibibyte", "kibibytes"], Dim::Data, 1024.0),
    (&["mib", "mebibyte", "mebibytes"], Dim::Data, 1_048_576.0),
    (
        &["gib", "gibibyte", "gibibytes"],
        Dim::Data,
        1_073_741_824.0,
    ),
    (
        &["tib", "tebibyte", "tebibytes"],
        Dim::Data,
        1_099_511_627_776.0,
    ),
    (
        &["mbit", "mbits", "megabit", "megabits"],
        Dim::Data,
        125_000.0,
    ),
    (
        &["gbit", "gbits", "gigabit", "gigabits"],
        Dim::Data,
        125_000_000.0,
    ),
    (&["c", "°c", "celsius"], Dim::Temp, 0.0),
    (&["f", "°f", "fahrenheit"], Dim::Temp, 1.0),
    (&["k", "kelvin"], Dim::Temp, 2.0),
];

fn unit(name: &str) -> Option<(Dim, f64, &'static str)> {
    let n = name.trim().to_lowercase();
    UNITS
        .iter()
        .find(|(names, ..)| names.contains(&n.as_str()))
        .map(|(names, d, f)| (*d, *f, names[0]))
}

/// "5 km to mi", "5km in miles", "70f to c".
fn convert(q: &str) -> Option<(String, String)> {
    let lower = q.to_lowercase();
    let (left, to) = [" to ", " in ", " as ", " -> ", "->", "="]
        .iter()
        .find_map(|sep| lower.rsplit_once(sep))?;
    let left = left.trim();
    // Split the number from its unit: the number is the longest leading part
    // that parses.
    let split = left
        .char_indices()
        .map(|(i, _)| i)
        .chain([left.len()])
        .rev()
        .find(|&i| i > 0 && Parser::new(&left[..i]).parse().is_some())?;
    let value = Parser::new(&left[..split]).parse()?;
    let (from_dim, from_f, from_name) = unit(&left[split..])?;
    let (to_dim, to_f, to_name) = unit(to)?;
    if from_dim != to_dim {
        return None;
    }
    let out = if from_dim == Dim::Temp {
        let kelvin = match from_f as u8 {
            0 => value + 273.15,
            1 => (value - 32.0) * 5.0 / 9.0 + 273.15,
            _ => value,
        };
        match to_f as u8 {
            0 => kelvin - 273.15,
            1 => (kelvin - 273.15) * 9.0 / 5.0 + 32.0,
            _ => kelvin,
        }
    } else {
        value * from_f / to_f
    };
    let label = |n: &str| match n {
        "c" => "°C".to_string(),
        "f" => "°F".to_string(),
        "k" => "K".to_string(),
        "b" => "B".to_string(),
        "kb" | "mb" | "gb" | "tb" => n.to_uppercase(),
        "kib" => "KiB".into(),
        "mib" => "MiB".into(),
        "gib" => "GiB".into(),
        "tib" => "TiB".into(),
        "mbit" => "Mbit".into(),
        "gbit" => "Gbit".into(),
        _ => n.to_string(),
    };
    Some((
        format!("{} {} =", fmt(value), label(from_name)),
        format!("{} {}", fmt(out), label(to_name)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn val(q: &str) -> Option<String> {
        answer(q).map(|a| a.1)
    }

    #[test]
    fn sums() {
        assert_eq!(val("1+2*3").as_deref(), Some("7"));
        assert_eq!(val("(1+2)*3").as_deref(), Some("9"));
        assert_eq!(val("2^10").as_deref(), Some("1024"));
        assert_eq!(val("10/4").as_deref(), Some("2.5"));
        assert_eq!(val("sqrt 16").as_deref(), Some("4"));
        assert_eq!(val("15% of 80").as_deref(), Some("12"));
        assert_eq!(val("5!").as_deref(), Some("120"));
        assert_eq!(val("-3+5").as_deref(), Some("2"));
        assert_eq!(val("1,000*2").as_deref(), Some("2000"));
        assert_eq!(val("42"), None);
        assert_eq!(val("1,5*2").as_deref(), Some("3"));
        assert_eq!(val("0,125*8").as_deref(), Some("1"));
        assert_eq!(val("1.234,5+0").as_deref(), Some("1234.5"));
        assert_eq!(val("1,234.5+0").as_deref(), Some("1234.5"));
        assert_eq!(val("1,234,567+0").as_deref(), Some("1234567"));
        assert_eq!(val("1,5e3+0").as_deref(), Some("1500"));
        assert_eq!(val("1,2,3+0"), None);
        assert_eq!(val("firefox"), None);
        assert_eq!(val("x-ray"), None);
    }

    #[test]
    fn units() {
        assert_eq!(val("5 km to m").as_deref(), Some("5000 m"));
        assert_eq!(val("2,5 km to m").as_deref(), Some("2500 m"));
        assert_eq!(val("100 c to f").as_deref(), Some("212 °F"));
        assert_eq!(val("1 mi in km").as_deref(), Some("1.609344 km"));
        assert_eq!(val("2gb to mb").as_deref(), Some("2000 MB"));
        assert_eq!(val("5 kg to mi"), None);
    }
}
