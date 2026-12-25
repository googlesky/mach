//! Multiple languages. Contract: docs/PLAN.md section 10.
//!
//! The English sentence in the code is the key. Each other language is a `lang/<code>.po` file (gettext), and a
//! sentence it lacks shows in English. To add a language: add a `.po` file and a line in `LANGS`.

use crate::model::Str;
use crate::theme;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::{self, Display, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::{fs, io};

pub struct Lang {
    pub code: &'static str,
    /// The name of the language written in that language.
    pub name: &'static str,
    pub dec: char,   // decimal mark
    pub group: char, // thousands separator
    po: &'static str,
}

/// The first element is the default.
pub const LANGS: [Lang; 2] = [
    Lang { code: "en", name: "English", dec: '.', group: ',', po: "" },
    Lang { code: "vi", name: "Tiếng Việt", dec: ',', group: '.', po: include_str!("../lang/vi.po") },
];

static MAPS: LazyLock<Vec<HashMap<String, String>>> = LazyLock::new(|| LANGS.iter().map(|l| parse_po(l.po)).collect());
static CURRENT: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    // Tests run in parallel in one process, so there each thread keeps its own choice.
    static HERE: Cell<usize> = const { Cell::new(0) };
}

fn index() -> usize {
    if cfg!(test) { HERE.get() } else { CURRENT.load(Relaxed) }
}

pub fn lang() -> &'static Lang {
    LANGS.get(index()).unwrap_or(&LANGS[0])
}

/// An unknown code changes nothing and returns `false`.
pub fn set(code: &str) -> bool {
    let Some(i) = LANGS.iter().position(|l| l.code == code) else { return false };
    if cfg!(test) {
        HERE.set(i)
    } else {
        CURRENT.store(i, Relaxed)
    }
    true
}

/// Marks a key that sits in a `const` or a table, so the translation check finds it. Translate with `tr` when drawing.
pub const fn key(s: &'static str) -> &'static str {
    s
}

pub fn tr(key: &str) -> &str {
    #[cfg(test)]
    if HERE.get() == tests::PSEUDO {
        // A sentence passed through a variable is invisible to the source scan: catch it here, at run time.
        assert!(MAPS.iter().skip(1).all(|m| m.contains_key(key)), "key missing from the translation: {key:?}");
        return Box::leak(format!("[{key}]").into_boxed_str());
    }
    MAPS.get(index()).and_then(|m| m.get(key)).map_or(key, String::as_str)
}

/// `trf("{n} processes", &[("n", &count)])`: translate, then fill in. The translation decides the placeholder order.
pub fn trf(key: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(key.len() + 16);
    let mut rest = tr(key);
    // A single pass, so a value containing "{" is not filled in again.
    while let Some(i) = rest.find('{') {
        let Some(len) = rest[i..].find('}') else { break };
        out.push_str(&rest[..i]);
        let name = &rest[i + 1..i + len];
        match args.iter().find(|(k, _)| *k == name) {
            Some((_, v)) => {
                let _ = write!(out, "{v}");
            }
            None => {
                debug_assert!(false, "no value for {{{name}}} in {key:?}");
                out.push_str(&rest[i..=i + len]);
            }
        }
        rest = &rest[i + len + 1..];
    }
    out + rest
}

/// A sentence with a count: exactly 1 uses the key `one`, anything else `many`, with `{n}` grouped by thousands.
pub fn trn(n: u64, one: &str, many: &str, args: &[(&str, &dyn Display)]) -> String {
    let count = theme::count(n);
    let mut all = args.to_vec();
    all.push(("n", &count));
    trf(if n == 1 { one } else { many }, &all)
}

/// A number or text inside a `Msg`, formatted for the language at the moment it is shown.
#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    Text(Str),
    /// Key and name of an app: fixed names ("Linux kernel") are translated when shown.
    App(Str, Str),
    Count(u64),
    Bytes(u64),
    Rate(f32),
    Pct(f32),
    Dur(f64),
    Clock(i64),
    /// A decimal number and the number of digits after the mark.
    Num(f64, usize),
}

impl Display for Arg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&match self {
            Arg::Text(s) => return f.write_str(s),
            Arg::App(key, name) => return f.write_str(&crate::apps::display_name(key, name)),
            Arg::Count(n) => theme::count(*n),
            Arg::Bytes(b) => theme::bytes(*b),
            Arg::Rate(r) => theme::rate(*r),
            Arg::Pct(p) => theme::pct(*p),
            Arg::Dur(s) => theme::dur(*s),
            Arg::Clock(w) => theme::clock(*w),
            Arg::Num(v, dec) => theme::num(*v, *dec),
        })
    }
}

/// An untranslated sentence: the key and its values. Used for text kept in history, so that rewinding and then
/// changing language still comes out right.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Msg {
    key: &'static str,
    pub args: Vec<(&'static str, Arg)>,
}

impl Msg {
    pub fn new(key: &'static str) -> Self {
        Self { key, args: Vec::new() }
    }

    pub fn with(mut self, name: &'static str, arg: Arg) -> Self {
        self.args.push((name, arg));
        self
    }

    pub fn is_empty(&self) -> bool {
        self.key.is_empty()
    }
}

impl Display for Msg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let args: Vec<(&str, &dyn Display)> = self.args.iter().map(|(k, v)| (*k, v as &dyn Display)).collect();
        f.write_str(&trf(self.key, &args))
    }
}

/// The part of the `.po` format we use: `msgid`, `msgstr`, strings continued over lines, `#` comments.
/// Untranslated sentences (`msgstr ""`) and the file header (`msgid ""`) are skipped.
// ponytail: no msgctxt or msgid_plural. Needed for a language with several plural forms or a key with two meanings.
fn parse_po(text: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let (mut id, mut msg, mut in_msg) = (String::new(), String::new(), false);
    for line in text.lines().map(str::trim).chain(["msgid \"\""]) {
        let quoted = if let Some(r) = line.strip_prefix("msgid ") {
            if !id.is_empty() && !msg.is_empty() {
                map.insert(std::mem::take(&mut id), std::mem::take(&mut msg));
            }
            id.clear();
            msg.clear();
            in_msg = false;
            r
        } else if let Some(r) = line.strip_prefix("msgstr ") {
            in_msg = true;
            r
        } else if line.starts_with('"') {
            line
        } else {
            continue;
        };
        let body = quoted.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or_default();
        unquote(body, if in_msg { &mut msg } else { &mut id });
    }
    map
}

fn unquote(s: &str, out: &mut String) {
    let mut it = s.chars();
    while let Some(c) = it.next() {
        out.push(match c {
            '\\' => match it.next() {
                Some('n') => '\n',
                Some(c) => c,
                None => return,
            },
            c => c,
        });
    }
}

/// `$XDG_CONFIG_HOME/mach/lang`, or `~/.config/mach/lang` without it. `%APPDATA%\mach\lang` on Windows.
pub fn file() -> Option<PathBuf> {
    let dir = |k: &str| std::env::var_os(k).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        return Some(dir("APPDATA")?.join("mach/lang"));
    }
    Some(dir("XDG_CONFIG_HOME").or_else(|| Some(dir("HOME")?.join(".config")))?.join("mach/lang"))
}

/// Read the saved choice. If it cannot be read or the code is unknown, treat it as no choice.
pub fn load(path: &Path) {
    if let Ok(s) = fs::read_to_string(path) {
        set(s.trim());
    }
}

pub fn save(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap_or(path))?;
    fs::write(path, format!("{}\n", lang().code))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// A fake language: every sentence through `tr` becomes "[sentence]", so text without brackets was not translated.
    pub const PSEUDO: usize = usize::MAX;

    pub fn set_pseudo() {
        HERE.set(PSEUDO);
    }

    #[test]
    fn english_is_default_and_unknown_code_changes_nothing() {
        assert_eq!(lang().code, "en");
        assert!(set("vi") && !set("tlh"));
        assert_eq!((lang().code, theme::pct(1.5).as_str()), ("vi", "1,5%"));
        assert!(set("en"));
        assert_eq!(theme::pct(1.5), "1.5%");
        assert_eq!(tr("no such sentence"), "no such sentence");
    }

    #[test]
    fn stored_message_follows_the_language_in_use() {
        let m = Msg::new("CPU {total}, {avail} of RAM free, nothing is waiting.")
            .with("total", Arg::Pct(1.5))
            .with("avail", Arg::Bytes(3 << 30));
        assert_eq!(m.to_string(), "CPU 1.5%, 3.0 GiB of RAM free, nothing is waiting.");
        set("vi");
        assert_eq!(m.to_string(), "CPU 1,5%, RAM còn trống 3,0 GiB, không chương trình nào phải chờ.");
    }

    #[test]
    fn values_are_not_expanded_again() {
        assert_eq!(trf("{b} then {a}", &[("a", &"{b}"), ("b", &"x")]), "x then {b}");
        assert_eq!(trf("brace { stays", &[]), "brace { stays");
    }

    #[test]
    fn po_multiline_escape_and_untranslated() {
        let po = "msgid \"\"\nmsgstr \"Language: xx\\n\"\n\n# note\nmsgid \"say \"\n\"\\\"hi\\\"\"\nmsgstr \"chào \"\n\
                  \"\\\\ bạn\"\n\nmsgid \"later\"\nmsgstr \"\"\n";
        assert_eq!(parse_po(po), HashMap::from([("say \"hi\"".into(), "chào \\ bạn".into())]));
    }

    #[test]
    fn choice_survives_restart() {
        let dir = std::env::temp_dir().join(format!("mach-lang-{}", std::process::id()));
        let path = dir.join("mach/lang");
        set("vi");
        save(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "vi\n");
        set("en");
        load(&path);
        assert_eq!(lang().code, "vi");
        // A broken or missing file keeps the current choice.
        for bad in [&b"tlh\n"[..], &[0xff, 0xfe]] {
            fs::write(&path, bad).unwrap();
            load(&path);
            assert_eq!(lang().code, "vi");
        }
        load(&dir.join("missing"));
        assert_eq!(lang().code, "vi");
        fs::remove_dir_all(dir).unwrap();
    }

    fn sources(dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                sources(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let s = fs::read_to_string(&p).unwrap();
                let end =
                    ["#[cfg(test)]\nmod tests", "#[cfg(test)]\npub mod tests"].iter().filter_map(|m| s.find(m)).min();
                out.push(s[..end.unwrap_or(s.len())].into());
            }
        }
    }

    /// Every key in the code: the string right after `tr(`, `trf(`, `key(`, `Msg::new(`.
    fn used() -> BTreeSet<String> {
        let mut files = Vec::new();
        sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let mut keys = BTreeSet::new();
        for f in &files {
            let f: String = f.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
            for call in ["tr(", "trf(", "key(", "Msg::new("] {
                for (i, _) in f.match_indices(call) {
                    let ident = f[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
                    let Some(rest) = f[i + call.len()..].trim_start().strip_prefix('"').filter(|_| !ident) else {
                        continue;
                    };
                    let (mut end, mut escaped) = (0, false);
                    for (j, c) in rest.char_indices() {
                        match c {
                            '"' if !escaped => {
                                end = j;
                                break;
                            }
                            _ => escaped = c == '\\' && !escaped,
                        }
                    }
                    let mut key = String::new();
                    unquote(&rest[..end], &mut key);
                    keys.insert(key);
                }
            }
        }
        keys
    }

    fn holes(s: &str) -> BTreeSet<&str> {
        s.split('{').skip(1).filter_map(|p| Some(p.split_once('}')?.0)).collect()
    }

    /// Every translation must have all the sentences and the right placeholders, with no orphan sentence left.
    #[test]
    fn every_language_is_complete() {
        let used = used();
        assert!(used.len() > 5, "no keys found, the scan is broken");
        let accented: Vec<_> = used.iter().filter(|k| k.chars().any(|c| c.is_alphabetic() && !c.is_ascii())).collect();
        assert!(accented.is_empty(), "English keys containing accented letters: {accented:#?}");
        for (l, map) in LANGS.iter().zip(MAPS.iter()).skip(1) {
            let missing: Vec<_> = used.iter().filter(|k| !map.contains_key(*k)).collect();
            assert!(missing.is_empty(), "lang/{}.po is missing {}: {missing:#?}", l.code, missing.len());
            let stale: Vec<_> = map.keys().filter(|k| !used.contains(*k)).collect();
            assert!(stale.is_empty(), "lang/{}.po has extras: {stale:#?}", l.code);
            for (k, v) in map {
                assert_eq!(holes(k), holes(v), "lang/{}.po has wrong placeholders in {k:?}", l.code);
            }
        }
    }
}
