//! What may go into a problem report. Reports come from other people's PCs,
//! so text is left out unless it is known to be harmless: a log field nobody
//! listed here shows up as `<left out>`, not as its value.

use std::collections::HashMap;

const OUT: &str = "<left out>";

/// Log fields that hold a program: its file name or app ID.
const PROGRAMS: [&str; 6] = ["app", "exe", "launcher", "front", "chain", "aumid"];
/// Log fields that hold a path or command line: only the program's file name stays.
const PATHS: [&str; 5] = ["path", "file", "target", "line", "cmd"];
/// Log fields whose words come from Beckon itself.
const OWN_WORDS: [&str; 11] = [
    "version", "commit", "latest", "rule", "outcome", "thread", "dnd", "status", "k", "why",
    "looks",
];
/// Kept in full messages: file kinds that name a program or a line of code.
const FILE_KINDS: [&str; 4] = [".exe", ".dll", ".rs", ".dmp"];
/// What follows these words in a message is something the user typed.
const TYPED_AFTER: [&str; 1] = ["no place called "];
/// What follows these is an app, in logs of older versions.
const APP_AFTER: [&str; 1] = [" sent to "];

/// Entries that say little about a fault, or list apps for nothing.
const NOISE: [&str; 4] = [
    "cpu counters",
    "window program's parents",
    "pin's app",
    "hotkey ",
];

/// Windows' own programs and Beckon: named even when app names are hidden.
const SYSTEM: [&str; 14] = [
    "beckon.exe",
    "explorer.exe",
    "dwm.exe",
    "applicationframehost.exe",
    "shellexperiencehost.exe",
    "shellhost.exe",
    "searchhost.exe",
    "startmenuexperiencehost.exe",
    "textinputhost.exe",
    "systemsettings.exe",
    "taskmgr.exe",
    "lockapp.exe",
    "winlogon.exe",
    "rundll32.exe",
];

/// Account names too ordinary to be worth hiding: replacing them would only
/// garble the text.
const ORDINARY: [&str; 10] = [
    "user",
    "users",
    "admin",
    "administrator",
    "owner",
    "guest",
    "windows",
    "desktop",
    "beckon",
    "public",
];

fn noise(entry: &str) -> bool {
    NOISE.iter().any(|n| entry.starts_with(n)) && !entry.starts_with("hotkey problem")
}

pub struct Cleaner {
    /// Names to replace (lowercase), longest first, and what they become.
    names: Vec<(Vec<char>, &'static str)>,
    /// Program names become "app 1", "app 2"…
    hide_apps: bool,
    apps: HashMap<String, usize>,
}

impl Cleaner {
    /// For this PC and the signed-in user.
    pub fn new(hide_apps: bool) -> Cleaner {
        let var = |n: &str| std::env::var(n).unwrap_or_default();
        let profile = var("USERPROFILE");
        let folder = profile.rsplit(['\\', '/']).next().unwrap_or_default();
        let shown = crate::user::current().0;
        let mut people = vec![var("USERNAME"), folder.to_string(), shown.clone()];
        people.extend(shown.split_whitespace().map(str::to_string));
        Cleaner::with(
            &people,
            &[var("COMPUTERNAME"), var("USERDOMAIN")],
            hide_apps,
        )
    }

    fn with(people: &[String], pcs: &[String], hide_apps: bool) -> Cleaner {
        let mut names: Vec<(Vec<char>, &'static str)> = Vec::new();
        for (list, tag) in [(people, "<user>"), (pcs, "<pc>")] {
            for n in list {
                let low: String = n.trim().chars().map(lower).collect();
                let new = !names
                    .iter()
                    .any(|(have, _)| have.iter().collect::<String>() == low);
                if low.chars().count() >= 2 && !ORDINARY.contains(&low.as_str()) && new {
                    names.push((low.chars().collect(), tag));
                }
            }
        }
        names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
        Cleaner {
            names,
            hide_apps,
            apps: HashMap::new(),
        }
    }

    pub fn hides_apps(&self) -> bool {
        self.hide_apps
    }

    /// A program by its path, file name or app ID.
    pub fn program(&mut self, value: &str) -> String {
        let value = value.trim();
        let last = value.rsplit(['\\', '/']).next().unwrap_or(value).trim();
        if value.is_empty() {
            return "?".into();
        }
        let low = last.to_lowercase();
        if last.len() < value.len() && !low.ends_with(".exe") {
            // A path to something that isn't a program.
            return OUT.into();
        }
        if !self.hide_apps || SYSTEM.contains(&low.as_str()) {
            return self.names(last);
        }
        let n = self.apps.len() + 1;
        format!("app {}", self.apps.entry(low).or_insert(n))
    }

    /// One line of Beckon's log, or None if it doesn't belong in a report:
    /// debug lines, and the later lines of an entry (counters, file contents).
    pub fn log_line(&mut self, line: &str) -> Option<String> {
        let (time, rest) = line.split_once(' ')?;
        if !(time.ends_with('Z') && time.starts_with(|c: char| c.is_ascii_digit())) {
            return None;
        }
        let (level, entry) = rest.trim_start().split_once(' ')?;
        if !matches!(level, "INFO" | "WARN" | "ERROR") || noise(entry) {
            return None;
        }
        // Milliseconds are enough.
        let time = time.get(..23).unwrap_or(time);
        Some(format!("{time} {level:<5} {}", self.entry(entry)))
    }

    /// "message field=value field=value", as in the log.
    pub fn entry(&mut self, entry: &str) -> String {
        let (message, fields) = fields(entry);
        let mut out = self.text(message);
        for (name, value) in fields {
            let value = self.field(name, value);
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("{name}={value}"));
        }
        out
    }

    fn field(&mut self, name: &str, value: &str) -> String {
        let bare = value.trim().trim_matches('"').replace("\\\\", "\\");
        if name == "chain" {
            let list: Vec<String> = bare
                .trim_matches(['[', ']'])
                .split(',')
                .map(|p| p.trim().trim_matches('"'))
                .filter(|p| !p.is_empty())
                .map(|p| self.program(p))
                .collect();
            return format!("[{}]", list.join(", "));
        }
        if PROGRAMS.contains(&name) {
            return self.program(&bare);
        }
        if PATHS.contains(&name) {
            return match program_in(&bare) {
                Some(exe) => self.program(&exe),
                None if harmless(&bare) => bare,
                None => OUT.into(),
            };
        }
        if OWN_WORDS.contains(&name) || harmless(&bare) {
            return self.names(&bare);
        }
        OUT.into()
    }

    /// Free text: messages of Beckon, Windows and Rust. What they quote, and
    /// every path, link and mail address, goes.
    pub fn text(&mut self, s: &str) -> String {
        let mut s = s;
        let mut cut = false;
        for typed in TYPED_AFTER {
            if let Some(i) = s.find(typed) {
                s = &s[..i + typed.len()];
                cut = true;
            }
        }
        if self.hide_apps {
            for app in APP_AFTER {
                if let Some(i) = s.find(app) {
                    s = &s[..i + app.len()];
                    cut = true;
                }
            }
        }
        let c: Vec<char> = s.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < c.len() {
            let start = i == 0 || !c[i - 1].is_alphanumeric();
            // Not the key in "Alt+`".
            let key = i > 0 && c[i - 1] == '+';
            if matches!(c[i], '"' | '`' | '“') && !key {
                let end = closing(&c, i);
                let inside: String = c[i + 1..end.min(c.len())].iter().collect();
                let inside = inside.replace("\\\\", "\\");
                out.push_str(&match path_len(&inside.chars().collect::<Vec<_>>(), 0) {
                    Some(_) => self.path(&inside),
                    None => OUT.into(),
                });
                i = end + 1;
            } else if let Some(n) = path_len(&c, i).filter(|_| start) {
                let path: String = c[i..i + n].iter().collect();
                // The program ends the path, whatever was written after it.
                let (path, rest) = split_after_file(&path);
                out.push_str(&self.path(path));
                out.push_str(rest);
                i += n;
            } else if let Some(n) = word_len(&c, i).filter(|_| start) {
                let word: String = c[i..i + n].iter().collect();
                if word.contains("://") {
                    out.push_str("<link>");
                } else if word.contains('@') {
                    out.push_str("<mail>");
                } else if self.hide_apps && word.to_lowercase().ends_with(".exe") {
                    out.push_str(&self.program(&word));
                } else {
                    out.push_str(&word);
                }
                i += n;
            } else {
                out.push(c[i]);
                i += 1;
            }
        }
        if cut {
            out.push_str(OUT);
        }
        self.names(&out)
    }

    /// A path cut down to the file name of a program or source file.
    fn path(&mut self, path: &str) -> String {
        let last = path.rsplit(['\\', '/']).next().unwrap_or_default().trim();
        let low = last.to_lowercase();
        if low.ends_with(".exe") {
            self.program(last)
        } else if FILE_KINDS.iter().any(|k| low.ends_with(k)) {
            last.to_string()
        } else {
            "<path>".into()
        }
    }

    /// `s` without the names of the user and the PC.
    pub fn names(&self, s: &str) -> String {
        let c: Vec<char> = s.chars().collect();
        let low: Vec<char> = c.iter().map(|&x| lower(x)).collect();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        'next: while i < c.len() {
            for (name, tag) in &self.names {
                let end = i + name.len();
                if end > c.len() || low[i..end] != name[..] {
                    continue;
                }
                // Short names are part of too many words.
                let alone = (i == 0 || !c[i - 1].is_alphanumeric())
                    && (end == c.len() || !c[end].is_alphanumeric());
                if alone || name.len() >= 5 {
                    out.push_str(tag);
                    i = end;
                    continue 'next;
                }
            }
            out.push(c[i]);
            i += 1;
        }
        out
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Where the text quoted from `i` on ends. Quotes that are never closed run
/// to the end. A backtick can be part of what it quotes, so the last one counts.
fn closing(c: &[char], i: usize) -> usize {
    match c[i] {
        '`' => (i + 1..c.len()).rev().find(|&j| c[j] == '`'),
        '“' => (i + 1..c.len()).find(|&j| c[j] == '”'),
        _ => {
            let mut j = i + 1;
            while j < c.len() && c[j] != '"' {
                j += if c[j] == '\\' && c.get(j + 1) == Some(&'"') && c.get(j + 2).is_some() {
                    2
                } else {
                    1
                };
            }
            (j < c.len()).then_some(j)
        }
    }
    .unwrap_or(c.len())
}

/// How long the path starting at `i` is: as far as it can go, since folder
/// names have spaces. None if none starts there.
fn path_len(c: &[char], i: usize) -> Option<usize> {
    let slash = |j: usize| matches!(c.get(j), Some('\\' | '/'));
    let head = match c.get(i)? {
        d if d.is_ascii_alphabetic() && c.get(i + 1) == Some(&':') && slash(i + 2) => 3,
        '\\' if c.get(i + 1) == Some(&'\\') && c.get(i + 2).is_some_and(|x| *x != ' ') => 2,
        open @ ('%' | '{') => {
            let close = if *open == '%' { '%' } else { '}' };
            let j = (i + 1..c.len().min(i + 40)).find(|&j| c[j] == close)?;
            if !slash(j + 1) {
                return None;
            }
            j + 2 - i
        }
        _ => return None,
    };
    let mut j = i + head;
    // The "?" of \\?\C:\ belongs to it.
    if c.get(j) == Some(&'?') {
        j += 1;
        if slash(j) && c.get(j + 2) == Some(&':') {
            j += 3;
        }
    }
    while j < c.len() && !matches!(c[j], '<' | '>' | '"' | '|' | '?' | '*' | ':' | '\n') {
        j += 1;
    }
    Some(j - i)
}

/// Splits "C:\a b\app.exe exited" after the file name, if it is clear where
/// that ends.
fn split_after_file(path: &str) -> (&str, &str) {
    let low = path.to_ascii_lowercase();
    for kind in FILE_KINDS {
        let Some(end) = low.find(kind).map(|i| i + kind.len()) else {
            continue;
        };
        let rest = &path[end..];
        if !rest.contains(['\\', '/']) && !rest.starts_with(|c: char| c.is_alphanumeric()) {
            return (&path[..end], rest);
        }
    }
    (path, "")
}

/// The length of the word at `i`.
fn word_len(c: &[char], i: usize) -> Option<usize> {
    let ends = |x: &char| x.is_whitespace() || matches!(x, '"' | '`' | '“' | '(' | ')' | '<' | '>');
    let n = c[i..].iter().position(ends).unwrap_or(c.len() - i);
    // Paths can start inside a word: `at=C:\`.
    let n = (1..n)
        .find(|&k| !c[i + k - 1].is_alphanumeric() && path_len(c, i + k).is_some())
        .unwrap_or(n);
    (n > 0).then_some(n)
}

/// The program file named in a command line or path.
fn program_in(line: &str) -> Option<String> {
    let low = line.to_ascii_lowercase();
    let end = low.find(".exe")? + 4;
    let name = line[..end].rsplit(['\\', '/', '"']).next()?;
    // "tool report.exe": without a folder, what belongs to the name is unclear.
    Some(name.to_string()).filter(|n| n.len() < end || !n.contains(' '))
}

/// Splits a log entry into its message and its fields.
fn fields(entry: &str) -> (&str, Vec<(&str, &str)>) {
    let b = entry.as_bytes();
    let mut at: Vec<(usize, usize)> = Vec::new(); // start of the name, of the value
    let mut i = 0;
    while i < b.len() {
        if i == 0 || b[i - 1] == b' ' {
            let n = b[i..]
                .iter()
                .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || **c == b'_')
                .count();
            if n > 0 && b.get(i + n) == Some(&b'=') {
                at.push((i, i + n + 1));
                i += n + 1;
                // A quoted value may hold anything, also what looks like a field.
                if b.get(i) == Some(&b'"') {
                    i += 1;
                    while i < b.len() && b[i] != b'"' {
                        i += if b[i] == b'\\' { 2 } else { 1 };
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    let message = at.first().map_or(entry, |f| &entry[..f.0]).trim_end();
    let list = at
        .iter()
        .enumerate()
        .map(|(k, &(name, value))| {
            let end = at.get(k + 1).map_or(entry.len(), |next| next.0);
            (&entry[name..value - 1], entry[value..end].trim_end())
        })
        .collect();
    (message, list)
}

/// Numbers, switches, points and rectangles.
fn harmless(value: &str) -> bool {
    const WORDS: [&str; 10] = [
        "true", "false", "Some", "None", "Ok", "RECT", "left", "top", "right", "bottom",
    ];
    if let Some(hex) = value.strip_prefix("0x") {
        return hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    value
        .split(|c: char| !c.is_ascii_alphabetic() && c.is_ascii())
        .all(|w| w.is_empty() || WORDS.contains(&w))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaner(hide: bool) -> Cleaner {
        let own = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Cleaner::with(
            &own(&["Yae", "Jordan Smithson", "Jordan", "Smithson"]),
            &own(&["RAVEN-PC"]),
            hide,
        )
    }

    fn log(line: &str) -> String {
        let line = format!("2026-12-27T07:00:01.123456Z  INFO {line}");
        let out = cleaner(false).log_line(&line).unwrap();
        out.strip_prefix("2026-12-27T07:00:01.123 INFO  ")
            .unwrap()
            .to_string()
    }

    #[test]
    fn fields_stay_only_when_known() {
        assert_eq!(
            log("bars built bars=2 monitor=1 auto=true"),
            "bars built bars=2 monitor=1 auto=true"
        );
        assert_eq!(
            log("unpinned from the bar by dragging name=Divorce papers 2026"),
            "unpinned from the bar by dragging name=<left out>"
        );
        // A value that looks like more fields, quoted or not.
        assert_eq!(
            log(r#"open failed args="a exe=b.exe secret" n=1"#),
            "open failed args=<left out> n=1"
        );
        assert_eq!(log("x title=my exe=c.exe"), "x title=<left out> exe=c.exe");
        assert_eq!(
            log("work area set work=RECT { left: 0, top: -5, right: 10, bottom: 8 } monitor=1"),
            "work area set work=RECT { left: 0, top: -5, right: 10, bottom: 8 } monitor=1"
        );
        assert_eq!(
            log("refused cmd=6 posted=true"),
            "refused cmd=6 posted=true"
        );
        assert_eq!(log("night head=0x43f"), "night head=0x43f");
        // Words in another script are no numbers.
        assert_eq!(log("x n=秘密"), "x n=<left out>");
    }

    #[test]
    fn paths_become_program_names() {
        assert_eq!(
            log(
                r#"x target=C:\Users\Yae\My stuff\Tax.pdf aumid= exe=c:\users\yae\apps\foo bar.exe ok=true"#
            ),
            "x target=<left out> aumid=? exe=foo bar.exe ok=true"
        );
        assert_eq!(
            log(
                r#"startup app started line="C:\Program Files\Wave Link\WaveLink.exe" --profile Work"#
            ),
            "startup app started line=WaveLink.exe"
        );
        // Why a startup app was started or not, and which one it was.
        assert_eq!(
            log(
                r#"startup entry skipped name=Smithson sync app=OneDrive.exe why="turned off in Windows""#
            ),
            "startup entry skipped name=<left out> app=OneDrive.exe why=turned off in Windows"
        );
        assert_eq!(
            log(
                r#"parents pid=4 exe="game.exe" chain=["steam.exe", "C:\\x y\\z.exe"] launcher="steam.exe""#
            ),
            "parents pid=4 exe=game.exe chain=[steam.exe, z.exe] launcher=steam.exe"
        );
        let mut c = cleaner(false);
        assert_eq!(
            c.text(r"could not write C:\Users\Someone Else\a b\notes.txt: denied (os error 5)"),
            "could not write <path>: denied (os error 5)"
        );
        assert_eq!(
            c.text(r"panicked at C:\Users\x\.cargo\registry\toml\src\de.rs:12:3:"),
            "panicked at de.rs:12:3:"
        );
        assert_eq!(
            c.text(r"panicked at src\bar.rs:12:3:"),
            r"panicked at src\bar.rs:12:3:"
        );
        assert_eq!(c.text(r"C:\a b\app.exe exited"), "app.exe exited");
        assert_eq!(c.text(r"C:\x.exe files\secret.txt"), "<path>");
        assert_eq!(c.text(r"dump=C:\Users\x\beckon-1.dmp"), "dump=beckon-1.dmp");
        assert_eq!(c.text(r"\\server\share\plan.docx gone"), "<path>");
        assert_eq!(c.text(r"\\?\C:\a\plan.docx"), "<path>");
        assert_eq!(c.text(r"%APPDATA%\x\y"), "<path>");
        assert_eq!(c.text("100% done"), "100% done");
    }

    #[test]
    fn quotes_links_and_names_go() {
        let mut c = cleaner(false);
        assert_eq!(
            c.text("byte index 3 is not a char boundary; it is inside 'é' (bytes 2..4) of `my ` secret`"),
            "byte index 3 is not a char boundary; it is inside 'é' (bytes 2..4) of <left out>"
        );
        assert_eq!(
            c.text(r#"unknown key "a \"b" in "never closed"#),
            "unknown key <left out> in <left out>"
        );
        assert_eq!(
            c.text(r#"file "C:\\Users\\x\\discord.exe" gone"#),
            "file discord.exe gone"
        );
        assert_eq!(
            c.text("see https://a.b/c?q=me or me@x.org"),
            "see <link> or <mail>"
        );
        assert_eq!(
            c.text("weather not read: no place called Springfield"),
            "weather not read: no place called <left out>"
        );
        assert_eq!(
            c.text("yae on raven-pc, JORDAN SMITHSON"),
            "<user> on <pc>, <user>"
        );
        assert_eq!(c.text("Alt+` is already used"), "Alt+` is already used");
        assert_eq!(c.text("yaes xsmithsonx"), "yaes x<user>x");
    }

    #[test]
    fn hidden_apps_get_the_same_number_each_time() {
        let mut c = cleaner(true);
        assert_eq!(c.entry("quiet app=Discord.exe"), "quiet app=app 1");
        assert_eq!(c.program(r"C:\x\Game.exe"), "app 2");
        assert_eq!(c.program("discord.exe"), "app 1");
        assert_eq!(c.program(r"C:\Windows\explorer.exe"), "explorer.exe");
        assert_eq!(c.text(r"C:\x\game.exe closed"), "app 2 closed");
        assert_eq!(
            c.text("media button Next sent to Spotify: taken true"),
            "media button Next sent to <left out>"
        );
    }

    #[test]
    fn only_whole_log_entries_count() {
        let mut c = cleaner(false);
        assert_eq!(c.log_line("3 | name = \"secret\""), None);
        assert_eq!(c.log_line("  mouse hook: 5 calls"), None);
        assert_eq!(
            c.log_line("2026-12-27T07:00:01.123456Z DEBUG query x"),
            None
        );
        assert_eq!(
            c.log_line("2026-12-27T07:00:01.123456Z  INFO cpu counters:"),
            None
        );
    }
}
