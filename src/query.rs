//! Contract: docs/PLAN.md section 3.2. Filter box syntax: section 7.4.

use crate::apps::display_name;
use crate::model::{App, Proc};

const MIB: f32 = 1024.0 * 1024.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Num {
    Cpu,
    Ram,
    Io,
    Net,
    Gpu,
    Pid,
    Nice,
    Threads,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
}

#[derive(Clone, Debug)]
enum Kind {
    Num(Num, Op, f32),
    User(String),    // normalised: lowercase
    AppName(String), // normalised: lowercase
    AppKey(String),  // `App.key` verbatim, exact match
    State(char),
    Text(String), // normalised: lowercase, accents stripped
}

#[derive(Clone, Debug)]
struct Term {
    neg: bool,
    kind: Kind,
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    terms: Vec<Term>,
    pub bad: Vec<String>, // bad: malformed tokens, painted in the danger colour in the filter box
}

pub fn parse(s: &str) -> Query {
    let mut q = Query::default();
    for tok in tokens(s) {
        match term(tok) {
            Some(t) => q.terms.push(t),
            None => q.bad.push(tok.to_string()),
        }
    }
    q
}

/// Splits tokens at whitespace, except whitespace inside `app="..."`. Tokens are slices of `s`.
pub fn tokens(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        rest = rest.trim_start();
        let quoted =
            ["app=\"", "!app=\""].iter().find(|p| rest.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)));
        // Inside quotes `\` escapes the next character. With the quote still open, the token runs to the end.
        let from = quoted.map_or(0, |p| {
            let mut escaped = false;
            let close = rest[p.len()..].char_indices().find(|&(_, c)| {
                let end = !escaped && c == '"';
                escaped = !escaped && c == '\\';
                end
            });
            close.map_or(rest.len(), |(i, _)| p.len() + i + 1)
        });
        let end = rest[from..].find(char::is_whitespace).map_or(rest.len(), |i| from + i);
        let (tok, tail) = rest.split_at(end);
        rest = tail;
        (!tok.is_empty()).then_some(tok)
    })
}

/// Writes `key` as an `app=` value so that `parse` reads exactly it back.
pub fn quote(key: &str) -> String {
    if !key.is_empty() && !key.starts_with('"') && !key.contains(char::is_whitespace) {
        return key.to_owned();
    }
    format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""))
}

// `"..."` must close properly at the end; without quotes the value is taken verbatim.
fn unquote(val: &str) -> Option<String> {
    let Some(inner) = val.strip_prefix('"') else { return Some(val.to_owned()).filter(|v| !v.is_empty()) };
    let mut out = String::new();
    let mut chars = inner.chars();
    loop {
        match chars.next()? {
            '"' => return chars.next().is_none().then_some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
}

fn term(tok: &str) -> Option<Term> {
    let (neg, body) = match tok.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, tok),
    };
    if body.is_empty() || body.starts_with('!') {
        return None;
    }
    let kind = match body.find([':', '<', '>', '=']) {
        None => Kind::Text(norm(body, true)),
        Some(i) if body[i..].starts_with(':') => colon_term(&body[..i], &body[i + 1..], body)?,
        Some(i) if body[i..].starts_with('=') && body[..i].eq_ignore_ascii_case("app") => {
            Kind::AppKey(unquote(&body[i + 1..])?)
        }
        Some(i) => num_term(body, i)?,
    };
    Some(Term { neg, kind })
}

// The `:` keys are only user, app, state. With an unknown key the whole token is plain search text, because real names
// can contain a colon.
fn colon_term(key: &str, val: &str, body: &str) -> Option<Kind> {
    match key.to_ascii_lowercase().as_str() {
        "user" if !val.is_empty() => Some(Kind::User(norm(val, false))),
        "app" if !val.is_empty() => Some(Kind::AppName(norm(val, false))),
        "user" | "app" => None,
        "state" => {
            let mut cs = val.chars();
            match (cs.next(), cs.next()) {
                (Some(c), None) => Some(Kind::State(c)),
                _ => None,
            }
        }
        _ => Some(Kind::Text(norm(body, true))),
    }
}

// body[i] is one of `<`, `>`, `=`.
fn num_term(body: &str, i: usize) -> Option<Kind> {
    let rest = &body[i..];
    let (op, len) = if rest.starts_with(">=") {
        (Op::Ge, 2)
    } else if rest.starts_with("<=") {
        (Op::Le, 2)
    } else if rest.starts_with('>') {
        (Op::Gt, 1)
    } else if rest.starts_with('<') {
        (Op::Lt, 1)
    } else {
        (Op::Eq, 1)
    };
    let num = match body[..i].to_ascii_lowercase().as_str() {
        "cpu" => Num::Cpu,
        "ram" => Num::Ram,
        "io" => Num::Io,
        "net" => Num::Net,
        "gpu" => Num::Gpu,
        "pid" => Num::Pid,
        "nice" => Num::Nice,
        "threads" => Num::Threads,
        _ => return None,
    };
    let v = &body[i + len..];
    let val = match num {
        Num::Ram | Num::Io | Num::Net => parse_bytes(v)?,
        _ => parse_num(v)?,
    };
    Some(Kind::Num(num, op, val))
}

// Both the comma and the dot are decimal marks. Only finite numbers are accepted.
fn parse_num(s: &str) -> Option<f32> {
    s.replace(',', ".").parse::<f32>().ok().filter(|x| x.is_finite())
}

// No suffix means MiB. K, M, G are base 1024, case-insensitive. The result is in bytes.
fn parse_bytes(s: &str) -> Option<f32> {
    let (num, mul) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1024.0),
        Some('m' | 'M') => (&s[..s.len() - 1], MIB),
        Some('g' | 'G') => (&s[..s.len() - 1], MIB * 1024.0),
        _ => (s, MIB),
    };
    let v = parse_num(num)? * mul;
    v.is_finite().then_some(v)
}

fn is_mark(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

// Strips Vietnamese accents, for lowercase letters only. to_lowercase has already lowercased the barred D before it
// gets here.
fn base(c: char) -> char {
    match c {
        'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ầ' | 'ấ' | 'ẩ' | 'ẫ' | 'ậ' => {
            'a'
        }
        'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ' => 'e',
        'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' => 'i',
        'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ờ' | 'ớ' | 'ở' | 'ỡ' | 'ợ' => {
            'o'
        }
        'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự' => 'u',
        'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
        'đ' => 'd',
        _ => c,
    }
}

// Lazy iteration, no allocation. Combining characters U+0300..U+036F (the NFD form) are dropped when stripping.
fn norm_chars(s: &str, strip: bool) -> impl Iterator<Item = char> + Clone + '_ {
    s.chars()
        .flat_map(char::to_lowercase)
        .filter(move |&c| !(strip && is_mark(c)))
        .map(move |c| if strip { base(c) } else { c })
}

fn norm(s: &str, strip: bool) -> String {
    norm_chars(s, strip).collect()
}

// needle is already normalised. The ASCII shortcut does not allocate. The general path walks each position lazily.
fn contains(text: &str, needle: &str, strip: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() && text.is_ascii() {
        // ponytail: straight O(n·m) scan, no index, enough for a few thousand names; upgrade when it gets slow
        return text.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()));
    }
    text.char_indices().any(|(i, _)| {
        let mut it = norm_chars(&text[i..], strip);
        needle.chars().all(|n| it.next() == Some(n))
    })
}

// A NaN measurement never matches. With `!`, a false condition makes the token true.
fn cmp(op: Op, m: f32, v: f32, int: bool) -> bool {
    if m.is_nan() {
        return false;
    }
    match op {
        Op::Gt => m > v,
        Op::Ge => m >= v,
        Op::Lt => m < v,
        Op::Le => m <= v,
        // pid, nice, threads are integers: absolute tolerance. Other measurements: 0.1% relative tolerance.
        Op::Eq => {
            let tol = if int { 1e-3 } else { 1e-3 * v.abs().max(1.0) };
            (m - v).abs() <= tol
        }
    }
}

fn is_int(n: Num) -> bool {
    matches!(n, Num::Pid | Num::Nice | Num::Threads)
}

fn proc_num(n: Num, p: &Proc) -> f32 {
    match n {
        Num::Cpu => p.cpu,
        Num::Ram => p.mem as f32,
        Num::Io if p.io_ok => p.io_r + p.io_w,
        Num::Net if p.net_ok => p.net_rx + p.net_tx,
        Num::Io | Num::Net => f32::NAN,
        Num::Gpu => p.gpu,
        Num::Pid => p.key.pid as f32,
        Num::Nice => p.nice as f32,
        Num::Threads => p.threads as f32,
    }
}

// Keys that mean nothing for an app (pid, nice, threads) return NaN, so they do not match.
fn app_num(n: Num, a: &App) -> f32 {
    match n {
        Num::Cpu => a.cpu,
        Num::Ram => a.mem as f32,
        Num::Io => a.io_r + a.io_w,
        Num::Net => a.net_rx + a.net_tx,
        Num::Gpu => a.gpu,
        Num::Pid | Num::Nice | Num::Threads => f32::NAN,
    }
}

fn proc_m(k: &Kind, p: &Proc, app_name: &str) -> bool {
    match k {
        Kind::Num(n, op, v) => cmp(*op, proc_num(*n, p), *v, is_int(*n)),
        Kind::User(s) => contains(&p.user, s, false),
        Kind::AppName(s) => contains(app_name, s, false),
        Kind::AppKey(k) => *p.app == **k,
        Kind::State(c) => (p.state as char).eq_ignore_ascii_case(c),
        Kind::Text(s) => contains(&p.name, s, true) || contains(&p.cmd, s, true) || contains(app_name, s, true),
    }
}

// user and state mean nothing for an app, so they do not match.
fn app_m(k: &Kind, a: &App) -> bool {
    match k {
        Kind::Num(n, op, v) => cmp(*op, app_num(*n, a), *v, is_int(*n)),
        Kind::User(_) | Kind::State(_) => false,
        Kind::AppKey(k) => *a.key == **k,
        // Matches both the stored name (English) and the displayed one.
        Kind::AppName(s) => contains(&a.name, s, false) || contains(&display_name(&a.key, &a.name), s, false),
        Kind::Text(s) => contains(&a.name, s, true) || contains(&display_name(&a.key, &a.name), s, true),
    }
}

impl Query {
    pub fn hit_proc(&self, p: &Proc, app_name: &str) -> bool {
        self.terms.iter().all(|t| proc_m(&t.kind, p, app_name) != t.neg)
    }

    pub fn hit_app(&self, a: &App) -> bool {
        self.terms.iter().all(|t| app_m(&t.kind, a) != t.neg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProcKey;
    use std::time::Instant;

    fn proc(name: &str) -> Proc {
        Proc { name: name.into(), ..Default::default() }
    }

    fn app(name: &str) -> App {
        App { key: name.to_lowercase().into(), name: name.into(), ..Default::default() }
    }

    fn hit(s: &str, p: &Proc) -> bool {
        parse(s).hit_proc(p, "")
    }

    #[test]
    fn number_operators_on_cpu() {
        let p = Proc { cpu: 10.0, ..proc("x") };
        assert!(!hit("cpu>10", &p));
        assert!(hit("cpu>=10", &p));
        assert!(!hit("cpu<10", &p));
        assert!(hit("cpu<=10", &p));
        assert!(hit("cpu=10", &p));
        assert!(hit("cpu>9,5", &p));
        assert!(hit("cpu>9.5", &p));
        assert!(!hit("cpu>10,5", &p));
        assert!(hit("cpu<10,5", &p));
    }

    #[test]
    fn keys_and_values_ignore_case() {
        let p = Proc { cpu: 10.0, user: "root".into(), ..proc("x") };
        assert!(hit("CPU>5", &p));
        assert!(hit("Cpu>=10", &p));
        assert!(hit("USER:ROOT", &p));
        assert!(hit("user:Root", &p));
    }

    #[test]
    fn decimal_mark_and_negative_numbers() {
        let p = Proc { cpu: 1.6, nice: -5, ..proc("x") };
        assert!(hit("cpu>1,5", &p));
        assert!(hit("cpu>1.5", &p));
        assert!(!hit("cpu>1,7", &p));
        assert!(hit("nice<0", &p));
        assert!(hit("nice=-5", &p));
        assert!(!hit("nice>-5", &p));
    }

    #[test]
    fn equality_allows_a_relative_error() {
        let p = Proc { cpu: 10.0, ..proc("x") };
        assert!(hit("cpu=10.005", &p)); // off by 0.005, under the threshold of 0.01
        assert!(!hit("cpu=10.02", &p)); // off by 0.02, over the threshold
        let z = Proc { cpu: 0.0, ..proc("x") };
        assert!(hit("cpu=0", &z));
        assert!(!hit("cpu=0.5", &z));
        assert!(hit("cpu=0.5", &Proc { cpu: 0.5, ..proc("x") }));
    }

    #[test]
    fn ram_suffixes_k_m_g_default_mib() {
        let p = Proc { mem: 600 * 1024 * 1024, ..proc("x") }; // 600 MiB = 629145600 bytes
        assert!(hit("ram>500M", &p));
        assert!(hit("ram>500", &p)); // no suffix means MiB
        assert!(!hit("ram>600M", &p));
        assert!(hit("ram>=600M", &p));
        assert!(hit("ram>=600", &p));
        assert!(hit("ram<=600", &p));
        assert!(!hit("ram>1G", &p));
        assert!(hit("ram<1,5G", &p)); // 1536 MiB
        assert!(hit("ram>0.5G", &p)); // 512 MiB
        assert!(!hit("ram>700000K", &p)); // 683.6 MiB
        assert!(hit("ram>=614400k", &p)); // 614400 KiB = 600 MiB, lowercase is accepted too
        assert!(!hit("ram>614400k", &p));
        assert!(hit("RAM>500M", &p));
        assert!(hit("ram=600M", &p));
        assert!(!hit("ram=601M", &p)); // off by 1 MiB, over 0.1%
        assert!(hit("ram=600.3M", &p)); // off by 0.3 MiB, within 0.1% of 600 MiB
    }

    #[test]
    fn io_and_net_add_both_directions() {
        let p = Proc {
            io_r: 3.0 * MIB,
            io_w: 2.0 * MIB,
            io_ok: true,
            net_rx: 1.0 * MIB,
            net_tx: 0.5 * MIB,
            net_ok: true,
            ..proc("x")
        };
        // io = 5 MiB/s, net = 1.5 MiB/s
        assert!(hit("io>=5M", &p));
        assert!(!hit("io>5M", &p));
        assert!(hit("io=5M", &p));
        assert!(hit("io>4999K", &p));
        assert!(!hit("io<5120K", &p));
        assert!(hit("io<=5120K", &p));
        assert!(hit("io>4", &p));
        assert!(hit("net=1536K", &p));
        assert!(!hit("net>1,5", &p));
        assert!(hit("net>=1,5", &p));
        assert!(hit("net<2", &p));
    }

    #[test]
    fn unreadable_io_and_net_match_nothing() {
        let p = Proc { io_r: MIB, io_w: MIB, io_ok: false, net_rx: MIB, net_tx: MIB, net_ok: false, ..proc("x") };
        assert!(!hit("io>0", &p));
        assert!(!hit("io=2M", &p));
        assert!(!hit("net>0", &p));
        // NaN does not match, so the negation is true
        assert!(hit("!io>0", &p));
        assert!(hit("!net>0", &p));
    }

    #[test]
    fn gpu_pid_threads_nice() {
        let p = Proc { gpu: 12.5, key: ProcKey { pid: 1234, start: 9 }, threads: 8, ..proc("x") };
        assert!(hit("gpu>12", &p));
        assert!(hit("gpu=12,5", &p));
        assert!(!hit("gpu<12", &p));
        assert!(hit("pid=1234", &p));
        assert!(hit("pid>1000", &p));
        assert!(!hit("pid<1000", &p));
        assert!(!hit("pid=1235", &p));
        assert!(hit("pid=1234.0005", &p)); // integer: absolute tolerance 0.001
        assert!(!hit("pid=1234.5", &p));
        assert!(hit("threads>=8", &p));
        assert!(!hit("threads>8", &p));
        assert!(hit("threads=8", &p));
        assert!(!hit("threads=8,5", &p));
    }

    #[test]
    fn nan_matches_nothing() {
        let p = Proc { cpu: f32::NAN, ..proc("x") };
        assert!(!hit("cpu>0", &p));
        assert!(!hit("cpu=0", &p));
        assert!(!hit("cpu<=0", &p));
        assert!(hit("!cpu>0", &p));
    }

    #[test]
    fn plain_text_matches_substrings_without_accents() {
        let p = Proc { name: "firefox".into(), cmd: "/usr/lib/firefox/firefox --new-window".into(), ..proc("x") };
        assert!(hit("fire", &p));
        assert!(hit("FIRE", &p));
        assert!(hit("--new", &p)); // searches in cmd
        assert!(!hit("chrome", &p));
        // the app name is searched too
        assert!(parse("trình").hit_proc(&proc("bash"), "Trình duyệt Firefox"));
        assert!(parse("firefox").hit_proc(&proc("bash"), "Trình duyệt Firefox"));
        assert!(!parse("chrome").hit_proc(&proc("bash"), "Trình duyệt Firefox"));
    }

    #[test]
    fn search_ignores_vietnamese_accents() {
        let name = "x";
        let da_nang = "Đà Nẵng";
        assert!(parse("da nang").hit_proc(&proc(name), da_nang));
        assert!(parse("đà").hit_proc(&proc(name), da_nang));
        assert!(parse("ĐÀ").hit_proc(&proc(name), da_nang));
        assert!(parse("nẵng").hit_proc(&proc(name), da_nang));
        assert!(parse("dà").hit_proc(&proc(name), da_nang));
        assert!(!parse("dong").hit_proc(&proc(name), da_nang));
        // NFD: the second word of the city name is N a U+0306 U+0303 n g
        let nfd = "N\u{61}\u{306}\u{303}ng";
        assert!(parse("nang").hit_proc(&proc(name), nfd));
        assert!(parse("nẵng").hit_proc(&proc(name), nfd));
        // The barred d matches d, even on pure ASCII names
        assert!(parse("đ").hit_proc(&proc("sudo"), ""));
        assert!(!parse("đ").hit_proc(&proc("bash"), ""));
        // name with accents, typed without
        assert!(parse("sudo").hit_proc(&proc("Sudo Đọc"), ""));
    }

    #[test]
    fn negation_of_every_token_kind() {
        let root = Proc { user: "root".into(), cpu: 10.0, ..proc("bash") };
        assert!(!parse("!bash").hit_proc(&root, ""));
        assert!(parse("!firefox").hit_proc(&root, ""));
        assert!(!parse("!cpu>5").hit_proc(&root, ""));
        assert!(parse("!cpu>50").hit_proc(&root, ""));
        assert!(!parse("!user:root").hit_proc(&root, ""));
        assert!(parse("!user:alice").hit_proc(&root, ""));
        assert!(!parse("!state:s").hit_proc(&Proc { state: b'S', ..proc("x") }, ""));
        assert!(parse("!app:chrome").hit_proc(&root, "Firefox"));
    }

    #[test]
    fn every_token_must_match() {
        let p = Proc { cpu: 10.0, user: "root".into(), ..proc("bash") };
        assert!(parse("cpu>5 user:root bash").hit_proc(&p, ""));
        assert!(!parse("cpu>5 user:alice").hit_proc(&p, ""));
        assert!(!parse("cpu>50 bash").hit_proc(&p, ""));
    }

    #[test]
    fn state_takes_exactly_one_letter() {
        let p = Proc { state: b'S', ..proc("x") };
        assert!(parse("state:s").hit_proc(&p, ""));
        assert!(parse("state:S").hit_proc(&p, ""));
        assert!(!parse("state:R").hit_proc(&p, ""));
        assert!(parse("STATE:S").hit_proc(&p, ""));
        assert!(parse("state:S").bad.is_empty());
    }

    #[test]
    fn bad_tokens_are_kept_verbatim() {
        let wrong = [
            "cpu>abc",
            "foo>3",
            "cpu>",
            "!",
            "ram>5X",
            "!!cpu>1",
            "cpu=>3",
            "cpu==3",
            "cpu>nan",
            "ram>inf",
            "cpu>1,2,3",
            "ram>K",
            "cpu>=",
            ">3",
            "=",
            "!>3",
            "user:",
            "app:",
            "state:",
            "state:RS",
            "cpu>1G",
            "pid>1.5G",
        ];
        for tok in wrong {
            let q = parse(tok);
            assert_eq!(q.bad, vec![tok.to_string()], "token {tok}");
            // a malformed token creates no condition: every process matches
            assert!(q.hit_proc(&proc("anything"), ""), "token {tok}");
            assert!(q.hit_app(&app("anything")), "token {tok}");
        }
    }

    #[test]
    fn app_equals_matches_the_exact_key() {
        // Two Chromes with the same display name, one app whose name contains the other's whole key, keys with spaces,
        // parentheses, quotes, `\`.
        let keys = [
            "app:google-chrome",
            "app:com.google.Chrome",
            "app:google-chrome-beta",
            "cmd:a b:(c)",
            "cmd:a",
            "cmd:say \"hi\" now",
            "cmd:back\\slash x",
            "cmd:k=v>1",
            "cmd:Đám cưới",
            "kernel",
        ];
        for want in keys {
            for neg in [false, true] {
                let q = parse(&format!("{}app={}", if neg { "!" } else { "" }, quote(want)));
                assert!(q.bad.is_empty(), "{want}: {:?}", q.bad);
                for have in keys {
                    let p = Proc { app: have.into(), ..proc("x") };
                    let a = App { key: have.into(), ..app("Google Chrome") };
                    assert_eq!(q.hit_proc(&p, "Google Chrome"), (want == have) != neg, "{want} / {have}");
                    assert_eq!(q.hit_app(&a), (want == have) != neg, "{want} / {have}");
                }
            }
        }
        // Together with another token.
        let p = Proc { app: "cmd:a b:(c)".into(), cpu: 10.0, ..proc("x") };
        assert!(hit(r#"cpu>5 APP="cmd:a b:(c)" x"#, &p));
        assert!(!hit(r#"app="cmd:a b:(c)" cpu>50"#, &p));
        for bad in ["app=", "app=\"", "app=\"cmd:a b", "app=\"a\"b"] {
            assert_eq!(parse(bad).bad, [bad], "{bad}");
        }
        assert_eq!(tokens(" a  app=\"b c\" d ").collect::<Vec<_>>(), ["a", "app=\"b c\"", "d"]);
    }

    #[test]
    fn bad_tokens_do_not_block_good_ones() {
        let q = parse("cpu>abc ram>1G");
        assert_eq!(q.bad, vec!["cpu>abc".to_string()]);
        assert!(q.hit_proc(&Proc { mem: 2 * 1024 * 1024 * 1024, ..proc("x") }, ""));
        assert!(!q.hit_proc(&Proc { mem: 1024 * 1024, ..proc("x") }, ""));
        assert_eq!(parse("!cpu>x").bad, vec!["!cpu>x".to_string()]);
    }

    #[test]
    fn unknown_key_is_a_plain_token() {
        // a real name with a colon
        let p = proc("tmux: server");
        assert!(parse("tmux: server").bad.is_empty());
        assert!(hit("tmux:", &p));
        assert!(hit("foo:bar", &Proc { name: "foo:bar".into(), ..proc("x") }));
        assert!(!hit("foo:bar", &proc("foo")));
        assert!(parse("tmux: server").hit_proc(&p, ""));
        assert!(!parse("tmux: server").hit_proc(&proc("tmux"), ""));
    }

    #[test]
    fn empty_query_matches_everything() {
        let p = proc("bash");
        assert!(parse("").hit_proc(&p, ""));
        assert!(parse("   ").hit_proc(&p, ""));
        assert!(parse("").hit_app(&app("Firefox")));
        assert_eq!(parse("!").bad, vec!["!".to_string()]);
        assert!(parse("!").hit_proc(&p, ""));
    }

    #[test]
    fn app_without_a_value_matches_nothing() {
        let a = App {
            cpu: 50.0,
            mem: 600 * 1024 * 1024,
            key: "firefox".into(),
            name: "Firefox".into(),
            ..Default::default()
        };
        assert!(parse("cpu>40").hit_app(&a));
        assert!(parse("ram>500M").hit_app(&a));
        assert!(parse("fire").hit_app(&a));
        assert!(parse("app:fire").hit_app(&a));
        assert!(parse("app:FIRE").hit_app(&a));
        assert!(!parse("app:chrome").hit_app(&a));
        assert!(!parse("pid>1").hit_app(&a));
        assert!(!parse("nice<0").hit_app(&a));
        assert!(!parse("threads>0").hit_app(&a));
        assert!(!parse("user:root").hit_app(&a));
        assert!(!parse("state:R").hit_app(&a));
        assert!(parse("!pid>1").hit_app(&a));
        assert!(parse("!user:root").hit_app(&a));
        assert!(!parse("xyz").hit_app(&a));
        let nan = App { cpu: f32::NAN, ..app("Firefox") };
        assert!(!parse("cpu>0").hit_app(&nan));
        assert!(parse("!cpu>0").hit_app(&nan));
    }

    #[test]
    fn app_search_ignores_accents() {
        let a = app("Đà Nẵng");
        assert!(parse("da nang").hit_app(&a));
        assert!(parse("nẵng").hit_app(&a));
        assert!(!parse("hue").hit_app(&a));
    }

    // Timing: cargo test --release -- --ignored --nocapture query::tests::bench_hit_proc
    #[test]
    #[ignore = "timing only, does not check the result"]
    fn bench_hit_proc() {
        let procs: Vec<Proc> = (0..1300)
            .map(|i| Proc {
                name: if i % 2 == 0 { format!("proc{i}").into() } else { format!("Đà Nẵng {i}").into() },
                cmd: "/usr/bin/some --flag".into(),
                user: "lan".into(),
                cpu: i as f32 * 0.01,
                mem: (i as u64) * 1024 * 1024,
                io_ok: true,
                io_r: 1.0,
                io_w: 2.0,
                ..Default::default()
            })
            .collect();
        let q = parse("cpu>1 ram>10M !user:root nang");
        let t = Instant::now();
        let n = procs.iter().filter(|p| q.hit_proc(p, "Firefox")).count();
        eprintln!("hit_proc 1300 times: {:?}, {n} matched", t.elapsed());
    }
}
