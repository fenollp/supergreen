//! Expressions saying which packages a setting is about.
//!
//! * `name` is the package `name`: all of its versions
//! * `name@version`: that version of it, a partial one such as `1.4` being any `1.4.x`
//! * `name:requirement`: the versions of it matching that requirement
//!
//! Each set of versions has one spelling (see [`spelling`]), others are rejected naming it.
//!
//! Requirements are Cargo's, as in `Cargo.toml`'s `[dependencies]` (`0.1.5` means `>=0.1.5, <0.2.0`,
//! pre-releases only match when asked for). They are parsed and matched by `semver`, as Cargo does:
//! <https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#version-requirement-syntax>
//!
//! `cargo-deny` reads these the same way:
//! <https://embarkstudios.github.io/cargo-deny/checks/cfg.html#package-specs>
//!
//! As do package ID specs for `name@version`, but not for `name:requirement`: there `name:1.4` is
//! `name@1.4`, meaning `1.4.*` rather than `^1.4`:
//! <https://doc.rust-lang.org/cargo/reference/pkgid-spec.html>
//!
//! Package names are those Cargo accepts, not only ASCII ones.
//!
//! Lists of them are `;`-separated: requirements hold commas (`0, >=0.11`), while neither they nor
//! package names can hold a `;`.

use std::{collections::BTreeSet, fmt};

use anyhow::{Result, anyhow, bail};
use semver::{Comparator, Op, Version, VersionReq};
use serde::{Deserialize, Serialize};
use unicode_ident::{is_xid_continue, is_xid_start};

const SEPARATOR: char = ';';
const VERSION: char = '@';
const REQUIREMENT: char = ':';

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct PkgExpr {
    pub(crate) name: String,
    pub(crate) versions: Option<Versions>,
}

/// As written, for [`PkgExpr`] to be written back the same way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Versions {
    /// `@version`
    Exactly(String),
    /// `:requirement`
    Matching(String),
}

impl Versions {
    fn requirement(&self) -> Result<VersionReq> {
        Ok(match self {
            Self::Exactly(version) => VersionReq::parse(&format!("={version}"))?,
            Self::Matching(req) => VersionReq::parse(req)?,
        })
    }
}

impl fmt::Display for PkgExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { name, versions } = self;
        match versions {
            Some(Versions::Exactly(version)) => write!(f, "{name}{VERSION}{version}"),
            Some(Versions::Matching(req)) => write!(f, "{name}{REQUIREMENT}{req}"),
            None => write!(f, "{name}"),
        }
    }
}

impl TryFrom<String> for PkgExpr {
    type Error = anyhow::Error;

    fn try_from(expr: String) -> Result<Self> {
        Self::parse(&expr, "Package expression")
    }
}

impl From<PkgExpr> for String {
    fn from(expr: PkgExpr) -> Self {
        expr.to_string()
    }
}

impl PkgExpr {
    fn parse(expr: &str, origin: &str) -> Result<Self> {
        let at = expr.find([VERSION, REQUIREMENT]);
        let (name, rest) = expr.split_at(at.unwrap_or(expr.len()));
        if !is_pkg_name(name) {
            bail!("{origin} {expr:?} is not a package name")
        }
        let mut chars = rest.chars();
        let versions = match chars.next() {
            None => None,
            Some(separator) => {
                let rest = chars.as_str();
                let spelled = spelling(name, separator, rest)
                    .map_err(|e| anyhow!("{origin} {expr:?} is not valid: {e}"))?;
                if spelled != expr {
                    // The one rewrite changing what's matched: only requirements leave pre-releases out
                    let but = if spelled == name {
                        format!(": mind that it also covers pre-releases, which {expr:?} doesn't")
                    } else {
                        String::new()
                    };
                    bail!("{origin} {expr:?} is to be written {spelled:?}{but}")
                }
                Some(match separator {
                    VERSION => Versions::Exactly(rest.to_owned()),
                    _ => Versions::Matching(rest.to_owned()),
                })
            }
        };
        Ok(Self { name: name.to_owned(), versions })
    }

    #[must_use]
    pub(crate) fn is_about(&self, name: &str, version: &Version) -> bool {
        self.name == name
            && self
                .versions
                .as_ref()
                .is_none_or(|versions| versions.requirement().is_ok_and(|req| req.matches(version)))
    }

    /// Ranks expressions about a same version: any version, then those matching a requirement, then
    /// those at a version, the more precise the better.
    #[must_use]
    pub(crate) fn specificity(&self) -> usize {
        match &self.versions {
            None => 0,
            Some(Versions::Matching(_)) => 1,
            Some(Versions::Exactly(version)) => {
                1 + version.split(['-', '+']).next().unwrap_or_default().split('.').count()
            }
        }
    }

    /// Whether these are requirements that some version of a same package matches both.
    #[must_use]
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        let (Some(Versions::Matching(a)), Some(Versions::Matching(b))) =
            (&self.versions, &other.versions)
        else {
            return false;
        };
        let (Ok(a), Ok(b)) = (VersionReq::parse(a), VersionReq::parse(b)) else { return false };
        // Whatever both match, some edge of either is in there
        self.name == other.name
            && a.comparators
                .iter()
                .chain(&b.comparators)
                .flat_map(edges)
                .chain([Version::new(0, 0, 0)])
                .any(|version| a.matches(&version) && b.matches(&version))
    }
}

type Triple = (u64, u64, u64);

fn first_of(Comparator { major, minor, patch, .. }: &Comparator) -> Triple {
    (*major, minor.unwrap_or(0), patch.unwrap_or(0))
}

/// The first version past those the (maybe partial) version of this comparator names.
fn past(Comparator { major, minor, patch, .. }: &Comparator) -> Triple {
    match (minor, patch) {
        (Some(minor), Some(patch)) => (*major, *minor, patch.saturating_add(1)),
        (Some(minor), None) => (*major, minor.saturating_add(1), 0),
        (None, _) => (major.saturating_add(1), 0, 0),
    }
}

fn edges(comparator: &Comparator) -> Vec<Version> {
    let (major, minor, patch) = first_of(comparator);
    let mut edges = vec![Version::new(major, minor, patch)];
    let (major_, minor_, patch_) = past(comparator);
    edges.push(Version::new(major_, minor_, patch_));
    if !comparator.pre.is_empty() {
        let pre = comparator.pre.as_str();
        edges.extend(
            [pre.to_owned(), format!("{pre}.0"), "0".to_owned()]
                .iter()
                .filter_map(|pre| Version::parse(&format!("{major}.{minor}.{patch}-{pre}")).ok()),
        );
    }
    edges
}

/// The releases a requirement matches: from the first version, up to but excluding the second.
/// Only for requirements without pre-releases.
fn bounds(req: &VersionReq) -> Result<(Triple, Option<Triple>)> {
    let (mut from, mut to) = ((0, 0, 0), None::<Triple>);
    for c in &req.comparators {
        let (first, past) = (first_of(c), past(c));
        let (lower, upper) = match c.op {
            Op::Exact | Op::Wildcard => (Some(first), Some(past)),
            Op::Greater => (Some(past), None),
            Op::GreaterEq => (Some(first), None),
            Op::Less => (None, Some(first)),
            Op::LessEq => (None, Some(past)),
            Op::Tilde if c.minor.is_some() => {
                (Some(first), Some((c.major, first.1.saturating_add(1), 0)))
            }
            Op::Tilde => (Some(first), Some(past)),
            Op::Caret => {
                let upper = match (c.major, c.minor, c.patch) {
                    (0, Some(0), Some(_)) => past,
                    (0, Some(minor), _) => (0, minor.saturating_add(1), 0),
                    (major, ..) => (major.saturating_add(1), 0, 0),
                };
                (Some(first), Some(upper))
            }
            op => bail!("unsupported operator {op:?}"),
        };
        from = lower.map_or(from, |lower| from.max(lower));
        to = upper.map_or(to, |upper| Some(to.map_or(upper, |to| to.min(upper))));
    }
    Ok((from, to))
}

/// The one way to write what `name` followed by `separator` then `rest` is about.
fn spelling(name: &str, separator: char, rest: &str) -> Result<String> {
    // Digits and dots, but for pre-release and build metadata: no operators, no wildcards
    let core = rest.split(['-', '+']).next().unwrap_or_default();
    if separator == VERSION
        && !core.is_empty()
        && core.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        VersionReq::parse(&format!("={rest}"))?;
        // Requirements ignore build metadata
        let version = rest.split('+').next().unwrap_or_default();
        return Ok(format!("{name}{VERSION}{version}"));
    }
    let req = VersionReq::parse(rest)?;

    // Pre-releases only match requirements naming them: don't reason about these, only tidy up
    if req.comparators.iter().any(|c| !c.pre.is_empty()) {
        if let [c @ Comparator { op: Op::Exact, minor: Some(minor), patch: Some(patch), .. }] =
            &*req.comparators
        {
            let Comparator { major, pre, .. } = c;
            return Ok(format!("{name}{VERSION}{major}.{minor}.{patch}-{pre}"));
        }
        let comparators: Vec<_> =
            req.comparators.iter().map(|c| c.to_string().replace('^', "")).collect();
        return Ok(format!("{name}{REQUIREMENT}{}", comparators.join(", ")));
    }

    let (from, to) = bounds(&req)?;
    if to.is_some_and(|to| to <= from) {
        bail!("it matches no version")
    }
    if from == (0, 0, 0) && to.is_none() {
        return Ok(name.to_owned());
    }

    let (major, minor, patch) = from;
    let partials =
        [format!("{major}"), format!("{major}.{minor}"), format!("{major}.{minor}.{patch}")];
    for (operator, prefix) in [("=", "@"), ("^", ":"), ("~", ":~")] {
        for partial in &partials {
            if bounds(&VersionReq::parse(&format!("{operator}{partial}"))?)? == (from, to) {
                return Ok(format!("{name}{prefix}{partial}"));
            }
        }
    }

    let short = |(major, minor, patch): Triple| match (minor, patch) {
        (0, 0) => format!("{major}"),
        (_, 0) => format!("{major}.{minor}"),
        _ => format!("{major}.{minor}.{patch}"),
    };
    let lower = (from != (0, 0, 0)).then(|| format!(">={}", short(from)));
    let upper = to.map(|to| format!("<{}", short(to)));
    let comparators: Vec<_> = lower.into_iter().chain(upper).collect();
    Ok(format!("{name}{REQUIREMENT}{}", comparators.join(", ")))
}

/// The expressions that are about none of these packages.
#[must_use]
pub(crate) fn unmatched(
    mut exprs: Vec<PkgExpr>,
    packages: &BTreeSet<(String, Version)>,
) -> Vec<PkgExpr> {
    exprs.retain(|expr| !packages.iter().any(|(name, version)| expr.is_about(name, version)));
    exprs
}

/// Parses a list of expressions, each given once.
pub(crate) fn parse_list(val: &str, origin: &str) -> Result<Vec<PkgExpr>> {
    let mut seen = BTreeSet::new();
    val.split(SEPARATOR)
        .map(|expr| {
            let expr = PkgExpr::parse(expr, origin)?;
            if !seen.insert(expr.clone()) {
                bail!("{origin} contains duplicates")
            }
            Ok(expr)
        })
        .collect()
}

/// Cargo's rule: an identifier as Unicode defines them, that may also start with `_` or hold `-`.
#[must_use]
pub(crate) fn is_pkg_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| is_xid_start(c) || c == '_')
        && chars.all(|c| is_xid_continue(c) || c == '-')
}

/// As [`parse_list`] reads them.
#[must_use]
pub(crate) fn to_list(exprs: &[PkgExpr]) -> String {
    let exprs: Vec<_> = exprs.iter().map(ToString::to_string).collect();
    exprs.join(&SEPARATOR.to_string())
}

#[cfg(test)]
mod which_ones {
    use std::collections::{BTreeMap, BTreeSet};

    use semver::{Version, VersionReq};
    use test_case::test_case;

    use super::{PkgExpr, Versions, is_pkg_name, parse_list, spelling, to_list, unmatched};

    #[test]
    fn lists_round_trip() {
        let val = "openssl-sys;zipsign-api@0.1.5;something_else:>=0.11, <1;mixed:~3.1.4";
        let exprs = parse_list(val, "$VAR").unwrap();
        let expr = |name: &str, versions| PkgExpr { name: name.to_owned(), versions };
        let matching = |req: &str| Some(Versions::Matching(req.to_owned()));
        assert_eq!(
            exprs,
            [
                expr("openssl-sys", None),
                expr("zipsign-api", Some(Versions::Exactly("0.1.5".to_owned()))),
                expr("something_else", matching(">=0.11, <1")),
                expr("mixed", matching("~3.1.4")),
            ]
        );
        assert_eq!(to_list(&exprs), val);
    }

    #[test_case("serde"; "ascii")]
    #[test_case("_a-1"; "underscore first")]
    #[test_case("café"; "accented")]
    #[test_case("包"; "ideograms")]
    fn names(name: &str) {
        assert!(is_pkg_name(name));
        assert_eq!(parse_list(name, "$VAR").unwrap()[0].name, name);
    }

    #[test_case(""; "empty")]
    #[test_case("1a"; "digit first")]
    #[test_case("-a"; "dash first")]
    #[test_case("a🦀"; "emoji")]
    #[test_case("a;"; "trailing separator")]
    #[test_case("a;a"; "twice")]
    #[test_case("a,b"; "comma separated")]
    #[test_case("a:"; "no requirement")]
    #[test_case("a:nope"; "bad requirement")]
    #[test_case("a:1:host"; "suffix")]
    #[test_case("a@"; "no version")]
    #[test_case("a@^1"; "operator after at")]
    #[test_case("a@=1.0.0"; "equals after at")]
    #[test_case("a@1.*"; "wildcard after at")]
    #[test_case("a@1.x"; "x after at")]
    #[test_case("a@1, <2"; "range after at")]
    #[test_case("a@1:2"; "both")]
    #[test_case("a b"; "not a name")]
    fn bad_lists(val: &str) {
        let err = parse_list(val, "$VAR").unwrap_err().to_string();
        assert!(err.starts_with("$VAR "), "{err}");
    }

    #[test_case(";"; "alone")]
    #[test_case("1;"; "after a version")]
    #[test_case("1;2"; "between versions")]
    #[test_case("1.0.0-a;b"; "in a pre release")]
    #[test_case("1.0.0+a;b"; "in build metadata")]
    fn requirements_never_hold_the_separator(req: &str) {
        assert!(VersionReq::parse(req).is_err());
    }

    #[test_case("1.4.3", &["1.4.3", "1.4.3+build"], &["1.4.2", "1.4.4", "1.5.0"]; "full")]
    #[test_case("1.4", &["1.4.0", "1.4.9"], &["1.3.9", "1.5.0"]; "minor")]
    #[test_case("1", &["1.0.0", "1.9.0"], &["0.9.0", "2.0.0"]; "major")]
    #[test_case("0.1.5", &["0.1.5"], &["0.1.9"]; "zero major")]
    #[test_case("1.0.0-alpha.1", &["1.0.0-alpha.1"], &["1.0.0-alpha.2", "1.0.0"]; "pre release")]
    fn at_a_version(version: &str, matched: &[&str], unmatched: &[&str]) {
        let expr = parse_list(&format!("a@{version}"), "$VAR").unwrap().remove(0);
        let matches = |version: &&str| expr.is_about("a", &Version::parse(version).unwrap());
        for version in matched {
            assert!(matches(version), "@{version} must match");
        }
        for version in unmatched {
            assert!(!matches(version), "@{version} must not match");
        }
    }

    #[test_case("a@=1.2.3", "a@1.2.3"; "equals after at")]
    #[test_case("a:=1.2.3", "a@1.2.3"; "equals")]
    #[test_case("a@1.2.3+b", "a@1.2.3"; "build metadata")]
    #[test_case("a@^1.2", "a:1.2"; "caret after at")]
    #[test_case("a@1.*", "a@1"; "wildcard after at")]
    #[test_case("a@ 1", "a@1"; "space")]
    #[test_case("a:^1.2", "a:1.2"; "caret")]
    #[test_case("a:1.2.0", "a:1.2"; "trailing zero")]
    #[test_case("a:1", "a@1"; "major")]
    #[test_case("a:0.1.0", "a@0.1"; "zero major")]
    #[test_case("a:0.0.3", "a@0.0.3"; "zero minor")]
    #[test_case("a:~1.2", "a@1.2"; "tilde")]
    #[test_case("a:1.2.*", "a@1.2"; "wildcard")]
    #[test_case("a:>= 1.5", "a:>=1.5"; "spaced")]
    #[test_case("a:>1", "a:>=2"; "above")]
    #[test_case("a:<=1.4", "a:<1.5"; "up to")]
    #[test_case("a:0, >=0.11", "a:>=0.11, <1"; "range")]
    #[test_case("a:>=1.2,<1.5", "a:>=1.2, <1.5"; "no space after comma")]
    #[test_case("a:>=1.2, <2", "a:1.2"; "range that is a caret")]
    #[test_case("a:=1.0.0-alpha", "a@1.0.0-alpha"; "pre release")]
    #[test_case("a:^1.0.0-alpha", "a:1.0.0-alpha"; "caret pre release")]
    fn to_be_written(expr: &str, spelled: &str) {
        let err = parse_list(expr, "$VAR").unwrap_err().to_string();
        assert_eq!(err, format!("$VAR {expr:?} is to be written {spelled:?}"));
        parse_list(spelled, "$VAR").unwrap();
    }

    #[test_case("a:*"; "any")]
    #[test_case("a:>=0"; "from zero")]
    #[test_case("a@*"; "any after at")]
    fn to_be_written_as_the_name(expr: &str) {
        let err = parse_list(expr, "$VAR").unwrap_err().to_string();
        let but = format!("mind that it also covers pre-releases, which {expr:?} doesn't");
        assert_eq!(err, format!("$VAR {expr:?} is to be written \"a\": {but}"));
        let pre = Version::parse("1.0.0-alpha").unwrap();
        assert!(parse_list("a", "$VAR").unwrap()[0].is_about("a", &pre));
        assert!(!VersionReq::STAR.matches(&pre));
    }

    /// Requirements of one and two comparators, over a few versions.
    fn requirements() -> (Vec<String>, Vec<String>) {
        let mut partials = vec![];
        for major in 0..3 {
            partials.push(format!("{major}"));
            for minor in 0..3 {
                partials.push(format!("{major}.{minor}"));
                partials.extend((0..3).map(|patch| format!("{major}.{minor}.{patch}")));
            }
        }
        let mut singles = vec![];
        for operator in ["", "~", "=", ">", ">=", "<", "<="] {
            singles.extend(partials.iter().map(|v| format!("{operator}{v}")));
        }
        singles.extend((0..3).map(|major| format!("{major}.*")));
        singles.extend((0..3).flat_map(|major| (0..3).map(move |m| format!("{major}.{m}.*"))));
        let pairs = singles
            .iter()
            .flat_map(|a| singles.iter().map(move |b| format!("{a}, {b}")))
            .filter(|pair| VersionReq::parse(pair).is_ok())
            .collect();
        (singles, pairs)
    }

    fn matched(req: &str) -> Vec<bool> {
        let req = VersionReq::parse(req).unwrap();
        let mut matched = vec![];
        for major in 0..5 {
            for minor in 0..5 {
                matched.extend((0..5).map(|patch| req.matches(&Version::new(major, minor, patch))));
            }
        }
        matched
    }

    #[test]
    fn one_spelling_per_set_of_versions() {
        let (singles, pairs) = requirements();
        let mut spellings = BTreeMap::new();
        for req in singles.iter().chain(&pairs) {
            let versions = matched(req);
            let Ok(spelled) = spelling("a", ':', req) else {
                assert!(!versions.contains(&true), "{req:?} matches some version");
                continue;
            };
            let known = spellings.entry(versions.clone()).or_insert_with(|| {
                let expr = parse_list(&spelled, "$VAR").unwrap().remove(0);
                let requirement =
                    expr.versions.map_or(VersionReq::STAR, |v| v.requirement().unwrap());
                assert_eq!(matched(&requirement.to_string()), versions, "{req:?} as {spelled:?}");
                spelled.clone()
            });
            assert_eq!(*known, spelled, "{req:?}");
        }
    }

    #[test]
    fn overlapping_requirements() {
        let (singles, _) = requirements();
        let expr = |req: &String| PkgExpr {
            name: "a".to_owned(),
            versions: Some(Versions::Matching(req.clone())),
        };
        for a in &singles {
            for b in &singles {
                let both = matched(a).iter().zip(matched(b)).any(|(a, b)| *a && b);
                assert_eq!(expr(a).overlaps(&expr(b)), both, "{a:?} and {b:?}");
            }
        }
    }

    #[test_case(">=1.0.0-alpha", "<1.0.0-beta", true; "between them")]
    #[test_case(">1.0.0-alpha, <1.0.0-beta", "=1.0.0-alpha.0", true; "just above")]
    #[test_case(">=1.0.0-beta, <1.0.0", "<=1.0.0-alpha, >=1.0.0-0", false; "apart")]
    #[test_case("<1.0.0-beta, >=1.0.0-0", "<1.0.0-alpha, >=1.0.0-0", true; "lowest")]
    fn overlapping_pre_releases(a: &str, b: &str, overlap: bool) {
        let expr = |req: &str| PkgExpr {
            name: "a".to_owned(),
            versions: Some(Versions::Matching(req.to_owned())),
        };
        assert_eq!(expr(a).overlaps(&expr(b)), overlap);
        assert_eq!(expr(b).overlaps(&expr(a)), overlap);
    }

    #[test]
    fn all_that_match_nothing() {
        let packages = BTreeSet::from(
            [("a", "1.2.0"), ("a", "2.0.0"), ("b", "0.1.0")]
                .map(|(name, version)| (name.to_owned(), Version::parse(version).unwrap())),
        );
        let exprs = parse_list("a;a@1;a@2.0.0;a@3;b@0.1;b@0.2;c;c@1", "$VAR").unwrap();
        assert_eq!(to_list(&unmatched(exprs, &packages)), "a@3;b@0.2;c;c@1");
    }

    /// The examples of <https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html>
    #[test_case("1.2.3", &["1.2.3", "1.9.0"], &["1.2.2", "2.0.0"]; "default")]
    #[test_case("1.2", &["1.2.0", "1.9.0"], &["1.1.9", "2.0.0"]; "default minor")]
    #[test_case("1", &["1.0.0", "1.9.0"], &["0.9.0", "2.0.0"]; "default major")]
    #[test_case("0.2.3", &["0.2.3", "0.2.9"], &["0.2.2", "0.3.0"]; "default zero major")]
    #[test_case("0.0.3", &["0.0.3"], &["0.0.2", "0.0.4"]; "default zero minor")]
    #[test_case("0.0", &["0.0.0", "0.0.9"], &["0.1.0"]; "default zero zero")]
    #[test_case("0", &["0.0.0", "0.9.0"], &["1.0.0"]; "default zero")]
    #[test_case("^1.2.3", &["1.2.3", "1.9.0"], &["1.2.2", "2.0.0"]; "caret")]
    #[test_case("~1.2.3", &["1.2.3", "1.2.9"], &["1.2.2", "1.3.0"]; "tilde")]
    #[test_case("~1.2", &["1.2.0", "1.2.9"], &["1.3.0"]; "tilde minor")]
    #[test_case("~1", &["1.0.0", "1.9.0"], &["2.0.0"]; "tilde major")]
    #[test_case("*", &["0.0.0", "9.0.0"], &[]; "wildcard")]
    #[test_case("1.*", &["1.0.0", "1.9.0"], &["0.9.0", "2.0.0"]; "wildcard minor")]
    #[test_case("1.2.*", &["1.2.0", "1.2.9"], &["1.1.9", "1.3.0"]; "wildcard patch")]
    #[test_case(">= 1.2.0", &["1.2.0", "2.0.0"], &["1.1.9"]; "at least")]
    #[test_case("> 1", &["2.0.0"], &["1.9.0"]; "above")]
    #[test_case("< 2", &["1.9.0"], &["2.0.0"]; "below")]
    #[test_case("= 1.2.3", &["1.2.3"], &["1.2.4"]; "exactly")]
    #[test_case(">= 1.2, < 1.5", &["1.2.0", "1.4.9"], &["1.1.9", "1.5.0"]; "multiple")]
    #[test_case("1.0", &["1.0.0"], &["1.0.0-alpha", "1.1.0-alpha"]; "no pre release")]
    #[test_case("1.0.0-alpha", &["1.0.0-beta", "1.0.0", "1.2.0"], &["1.0.1-alpha"]; "pre release")]
    #[test_case("1.0.0", &["1.0.0+21AF26D3"], &[]; "build metadata")]
    fn means_what_it_does_to_cargo(req: &str, matched: &[&str], unmatched: &[&str]) {
        // Whatever its spelling, accepted or not
        let versions = Some(Versions::Matching(req.to_owned()));
        let expr = PkgExpr { name: "a".to_owned(), versions };
        let matches = |version: &&str| expr.is_about("a", &Version::parse(version).unwrap());
        for version in matched {
            assert!(matches(version), "{req:?} must match {version}");
        }
        for version in unmatched {
            assert!(!matches(version), "{req:?} must not match {version}");
        }
    }
}
