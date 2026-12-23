//! `tordo import` — import catalog entries from a Rucio database.
//!
//! Reads the `shared_files` table of a Rucio SQLite database, groups the shared
//! video files into works (one film or one series), parses the release details
//! out of each file name, resolves every work to its TMDB id and writes the
//! matching `content/<type>-<id>.toml` entries the generator expects.
//!
//! Files already linked from an existing entry are skipped, so the import only
//! adds what is missing. Works whose TMDB match is uncertain are "doubtful": by
//! default the user is asked about them at the end; with --auto they are skipped.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use difflib::sequencematcher::SequenceMatcher;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

// --------------------------------------------------------------------------- //
// CLI
// --------------------------------------------------------------------------- //

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum DateMode {
    /// The file's own share time (default).
    Added,
    /// Today.
    Today,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    /// Human-readable.
    Txt,
    /// Full detail incl. releases/links, for tools.
    Json,
}

#[derive(Args)]
pub struct ImportArgs {
    /// Rucio database (default: ask, offering the daemon's own rucio.db or a
    /// ./rucio.db; $RUCIOD_DB_PATH/$RUCIOD_BASE_DIR and $XDG_DATA_HOME/rucio
    /// are honored).
    #[arg(long)]
    pub db: Option<String>,

    /// Catalog content directory where the .toml entries live (default: ask,
    /// offering a content/ under CATALOG_DIR, the current dir, or one up).
    #[arg(long)]
    pub content: Option<String>,

    /// TMDB v3 API key (query param); or set TMDB_API_KEY.
    #[arg(long, env = "TMDB_API_KEY")]
    pub tmdb_key: Option<String>,

    /// TMDB v4 read token (Bearer); or set TMDB_READ_TOKEN.
    #[arg(long, env = "TMDB_READ_TOKEN")]
    pub tmdb_token: Option<String>,

    /// Search/metadata language.
    #[arg(long, default_value = "es-ES")]
    pub lang: String,

    /// Treat DIR as a series library (repeatable; overrides name detection).
    #[arg(long, value_name = "DIR")]
    pub series: Vec<String>,

    /// Treat DIR as a films library (repeatable).
    #[arg(long, value_name = "DIR")]
    pub movies: Vec<String>,

    /// Treat DIR as a mixed/downloads folder (repeatable).
    #[arg(long, value_name = "DIR")]
    pub mixed: Vec<String>,

    /// Ignore DIR entirely — neither films nor series (repeatable). Its files are
    /// dropped without grouping or review.
    #[arg(long, value_name = "DIR")]
    pub skip: Vec<String>,

    /// Per-release date: the file's share time (default) or today.
    #[arg(long, value_enum, default_value = "added")]
    pub date: DateMode,

    /// Non-interactive: skip doubtful works instead of asking.
    #[arg(long)]
    pub auto: bool,

    /// Offline: group and parse only, no TMDB, no files written.
    #[arg(long)]
    pub plan: bool,

    /// Internal: set by the `extract` verb to write a links file instead of
    /// resolving against TMDB. Not a CLI flag.
    #[arg(skip)]
    pub export: Option<String>,

    /// Import from a links file written by `tordo extract`, instead of a DB.
    /// Mutually exclusive with --db (the links file is the source).
    #[arg(long, value_name = "PATH", conflicts_with = "db")]
    pub from_links_file: Option<String>,

    /// Write the resolved entries to one portable bundle file at PATH (instead of
    /// the content directory). Hand it to a maintainer to fold in with `merge`.
    #[arg(long, value_name = "PATH")]
    pub to_file: Option<String>,

    /// Query TMDB and build the report, but write no .toml files.
    #[arg(long)]
    pub dry_run: bool,

    /// Process at most N works (0 = all).
    #[arg(long, default_value_t = 0)]
    pub limit: usize,

    /// Also write a report file to PATH (off unless given).
    #[arg(long, value_name = "PATH")]
    pub report: Option<String>,

    /// Format of --report: txt (human) or json. Only used with --report.
    #[arg(long, value_enum, default_value = "txt")]
    pub report_format: ReportFormat,

    /// Do not consolidate split release blocks — write the raw grouping. By
    /// default an episode tagged differently from its siblings is folded back
    /// into their block as the entry is written.
    #[arg(long)]
    pub no_consolidate: bool,
}

#[derive(Args)]
pub struct ExtractArgs {
    /// Output links file to write (minified JSON).
    pub out: String,

    /// Rucio database (default: ask; same resolution as `import`).
    #[arg(long)]
    pub db: Option<String>,

    /// Catalog content directory to deduplicate against (default: ask).
    #[arg(long)]
    pub content: Option<String>,

    /// Treat DIR as a series library (repeatable).
    #[arg(long, value_name = "DIR")]
    pub series: Vec<String>,

    /// Treat DIR as a films library (repeatable).
    #[arg(long, value_name = "DIR")]
    pub movies: Vec<String>,

    /// Treat DIR as a mixed/downloads folder (repeatable).
    #[arg(long, value_name = "DIR")]
    pub mixed: Vec<String>,

    /// Ignore DIR entirely — neither films nor series (repeatable).
    #[arg(long, value_name = "DIR")]
    pub skip: Vec<String>,

    /// Per-release date: the file's share time (default) or today.
    #[arg(long, value_enum, default_value = "added")]
    pub date: DateMode,

    /// Process at most N works (0 = all).
    #[arg(long, default_value_t = 0)]
    pub limit: usize,
}

#[derive(Args)]
pub struct RepairArgs {
    /// Catalog content directory (default: ask; same resolution as `import`).
    #[arg(long)]
    pub content: Option<String>,

    /// TMDB v3 API key (query param); or set TMDB_API_KEY.
    #[arg(long, env = "TMDB_API_KEY")]
    pub tmdb_key: Option<String>,

    /// TMDB v4 read token (Bearer); or set TMDB_READ_TOKEN.
    #[arg(long, env = "TMDB_READ_TOKEN")]
    pub tmdb_token: Option<String>,

    /// Search/metadata language.
    #[arg(long, default_value = "es-ES")]
    pub lang: String,

    /// Apply confident remaps (rewrite the id, and the media type when the match
    /// is of the other kind). Without it, repair only reports.
    #[arg(long)]
    pub fix: bool,
}

#[derive(Args)]
pub struct ConsolidateArgs {
    /// Catalog content directory (default: ask; same resolution as `import`).
    #[arg(long)]
    pub content: Option<String>,

    /// Report what would change without writing anything.
    #[arg(long)]
    pub dry_run: bool,
}

/// `extract`: group a Rucio DB into works and write a links file (offline, no
/// TMDB). Reuses the import pipeline via its internal `export` path.
pub fn run_extract(args: ExtractArgs) -> Result<()> {
    run(ImportArgs {
        db: args.db,
        content: args.content,
        tmdb_key: None,
        tmdb_token: None,
        lang: "es-ES".to_string(),
        series: args.series,
        movies: args.movies,
        mixed: args.mixed,
        skip: args.skip,
        date: args.date,
        auto: false,
        plan: false,
        export: Some(args.out),
        from_links_file: None,
        to_file: None,
        dry_run: false,
        limit: args.limit,
        report: None,
        report_format: ReportFormat::Txt,
        no_consolidate: false,
    })
}

// --------------------------------------------------------------------------- //
// repair: find entries whose TMDB id is dead (404) and remap them
// --------------------------------------------------------------------------- //

/// Whether a TMDB id still resolves.
enum IdState {
    Alive,
    Dead,
    /// Could not decide (network error, rate limit, 5xx): leave it untouched.
    Transient(String),
}

/// GET the TMDB detail endpoint only to classify an id. Uses the same credential
/// as the search, so a `--tmdb-token` flag works without the env var too.
fn probe_id(media_type: &str, id: u64, token: &Option<String>, key: &Option<String>, lang: &str) -> IdState {
    let mut url = format!("https://api.themoviedb.org/3/{media_type}/{id}?language={lang}");
    let req = if let Some(t) = token {
        minreq::get(&url).with_header("Authorization", format!("Bearer {t}"))
    } else if let Some(k) = key {
        url.push_str(&format!("&api_key={}", pct_encode(k)));
        minreq::get(&url)
    } else {
        return IdState::Transient("no credential".into());
    };
    match req.send() {
        Ok(r) if r.status_code == 200 => IdState::Alive,
        Ok(r) if r.status_code == 404 => IdState::Dead,
        Ok(r) => IdState::Transient(format!("HTTP {}", r.status_code)),
        Err(e) => IdState::Transient(e.to_string()),
    }
}

/// Read `type` and `id` from a content ficha.
fn ficha_type_id(path: &Path) -> Result<(String, u64)> {
    let v: toml::Value =
        toml::from_str(&fs::read_to_string(path)?).with_context(|| format!("parsing {}", path.display()))?;
    let mt = v
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or_else(|| anyhow::anyhow!("{}: no type field", path.display()))?;
    let id = v
        .get("id")
        .and_then(|i| i.as_integer())
        .ok_or_else(|| anyhow::anyhow!("{}: no id field", path.display()))?;
    Ok((mt.to_string(), id as u64))
}

/// First link filename in a ficha (top-level `links` or the first release's),
/// percent-decoded. The title is derived from it.
fn first_link_name(path: &Path) -> Option<String> {
    let v: toml::Value = toml::from_str(&fs::read_to_string(path).ok()?).ok()?;
    fn first_link(v: &toml::Value) -> Option<String> {
        v.get("links")
            .and_then(|l| l.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.as_str())
            .map(|s| s.to_string())
    }
    if let Some(l) = first_link(&v) {
        return Some(link_name(&l));
    }
    for r in v.get("releases").and_then(|r| r.as_array())?.iter() {
        if let Some(l) = first_link(r) {
            return Some(link_name(&l));
        }
    }
    None
}

/// Print a resolution's ranked candidates; the top one is tagged when confident.
fn print_candidates(media_type: &str, res: &Resolution) {
    if res.candidates.is_empty() {
        println!("      {}", dim(&format!("no candidates ({})", res.reason)));
        return;
    }
    for (i, c) in res.candidates.iter().enumerate() {
        let year = if c.year.is_empty() { "—" } else { &c.year };
        let tag = if i == 0 && res.confident {
            green("  ← remap")
        } else {
            String::new()
        };
        println!(
            "      {media_type}-{} — {} ({year})  {}{tag}",
            c.id,
            c.title,
            dim(&format!("sim {:.2}", c.sim))
        );
    }
}

/// Rewrite a ficha's id (and media type, when it changes), moving the file to
/// `<new_type>-<new_id>.toml` so the filename keeps matching the id. Fails
/// instead of clobbering an existing entry.
fn apply_remap(path: &Path, new_type: &str, new_id: u64) -> Result<PathBuf> {
    let mut text = fs::read_to_string(path)?;
    let id_re = Regex::new(r"(?m)^(\s*id\s*=\s*)\d+").unwrap();
    if !id_re.is_match(&text) {
        bail!("no id line to rewrite");
    }
    text = id_re.replace(&text, |c: &regex::Captures| format!("{}{new_id}", &c[1])).into_owned();
    let type_re = Regex::new(r#"(?m)^(\s*type\s*=\s*)"[^"]*""#).unwrap();
    text = type_re.replace(&text, |c: &regex::Captures| format!("{}\"{new_type}\"", &c[1])).into_owned();

    // content/<subdir>/<file>.toml → the content root is two levels up.
    let content_root = path
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("unexpected content layout for {}", path.display()))?;
    let target = content_root.join(subdir(new_type)).join(format!("{new_type}-{new_id}.toml"));
    if target != path && target.exists() {
        bail!(format!("{} already exists", target.display()));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, &text)?;
    if target != path {
        fs::rename(path, &target)?;
    }
    Ok(target)
}

pub fn run_repair(args: RepairArgs) -> Result<()> {
    let content_dir = resolve_content(&args.content)?;
    if args.tmdb_token.is_none() && args.tmdb_key.is_none() {
        bail!(red(
            "error: no TMDB credential. Set TMDB_READ_TOKEN (v4) or TMDB_API_KEY (v3),\n       or pass --tmdb-token/--tmdb-key."
        ));
    }
    let cache_dir = content_dir.parent().unwrap_or(Path::new(".")).join("cache");
    let mut tmdb = Tmdb::new(
        args.tmdb_key.clone(),
        args.tmdb_token.clone(),
        args.lang.clone(),
        cache_dir.join("search"),
    );

    // Only an entry without a cached payload can be dead: a cached one resolved
    // fine. After a full `generate` this set is exactly the dead ids, so repair
    // touches TMDB for a handful, not the whole catalog.
    let mut uncached: Vec<(PathBuf, String, u64)> = Vec::new();
    for path in crate::collect_toml(&content_dir) {
        let (mt, id) = match ficha_type_id(&path) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("  {} {e}", red("!"));
                continue;
            }
        };
        let cache_file = cache_dir.join(subdir(&mt)).join(format!("{mt}-{id}.json"));
        if !cache_file.exists() {
            uncached.push((path, mt, id));
        }
    }
    if uncached.is_empty() {
        println!("{}", green("Every entry has a cached TMDB payload; nothing to repair."));
        return Ok(());
    }
    println!(
        "Probing {} uncached {} against TMDB…\n",
        bold(&uncached.len().to_string()),
        if uncached.len() == 1 { "entry" } else { "entries" }
    );

    let mut fixed = 0usize;
    let mut remappable = 0usize;
    let mut manual = 0usize;
    for (path, mt, id) in &uncached {
        match probe_id(mt, *id, &args.tmdb_token, &args.tmdb_key, &args.lang) {
            IdState::Alive => {
                println!("  {} {mt}-{id}: alive on TMDB, only uncached — run `generate`.", green("○"));
                continue;
            }
            IdState::Transient(why) => {
                println!("  {} {mt}-{id}: could not check ({why}); try again later.", yellow("?"));
                manual += 1;
                continue;
            }
            IdState::Dead => {}
        }

        let name = first_link_name(path);
        let title = name.as_deref().map(title_from_filename).unwrap_or_default();
        let year = name.as_deref().and_then(|n| YEAR_RE.captures(n).map(|c| c[1].to_string()));
        let shown = format!(
            "\"{title}\"{}",
            year.as_ref().map(|y| format!(" ({y})")).unwrap_or_default()
        );
        println!("  {} {mt}-{id} is dead (404) — {}", red("✗"), dim(&shown));
        if title.is_empty() {
            println!("      {}", yellow("no title to search; fix by hand."));
            manual += 1;
            continue;
        }

        let work = Work {
            media_type: mt.clone(),
            title: title.clone(),
            year: year.clone(),
            files: Vec::new(),
            warnings: BTreeSet::new(),
        };
        let same = resolve(mt, &work, &mut tmdb);
        print_candidates(mt, &same);

        // Pick the confident match: the same kind first, else the other kind (a
        // dead id is often a movie filed as tv, or vice versa).
        let mut chosen: Option<(String, i64)> =
            if same.confident { same.id.map(|i| (mt.clone(), i)) } else { None };
        if chosen.is_none() {
            let other = if mt == "tv" { "movie" } else { "tv" };
            let other_res = resolve(other, &work, &mut tmdb);
            if !other_res.candidates.is_empty() {
                println!("      {}", dim(&format!("also as {other}:")));
                print_candidates(other, &other_res);
            }
            // Strongest signal: the other kind holds a record with the SAME id —
            // the right id was filed under the wrong media type. Trust it even
            // when the filename year is off (release vs. premiere).
            if let Some(c) = other_res.candidates.iter().find(|c| c.id == *id as i64) {
                chosen = Some((other.to_string(), c.id));
            } else if other_res.confident {
                chosen = other_res.id.map(|i| (other.to_string(), i));
            }
        }

        match (&chosen, args.fix) {
            (Some((nt, nid)), true) => match apply_remap(path, nt, *nid as u64) {
                Ok(_) => {
                    let note = if nt != mt { format!(" (type {mt}→{nt})") } else { String::new() };
                    println!("      {} {mt}-{id} → {nt}-{nid}{note}", green("fixed:"));
                    fixed += 1;
                }
                Err(e) => {
                    println!("      {} {e}", red("could not fix:"));
                    manual += 1;
                }
            },
            (Some((nt, nid)), false) => {
                println!("      {} {nt}-{nid} (re-run with --fix to apply)", green("remap:"));
                remappable += 1;
            }
            (None, _) => {
                println!("      {}", yellow("no confident match; fix by hand."));
                manual += 1;
            }
        }
    }

    let plural = |n: usize| if n == 1 { "entry" } else { "entries" };
    println!();
    if fixed > 0 {
        println!("Repaired {} {}.", bold(&fixed.to_string()), plural(fixed));
        println!("Run `generate` to fetch the new ids into cache/.");
    }
    if remappable > 0 {
        println!(
            "{} {} have a confident remap — re-run with {} to apply.",
            bold(&remappable.to_string()),
            plural(remappable),
            bold("--fix")
        );
    }
    if manual > 0 {
        println!("{} {} need manual attention.", bold(&manual.to_string()), plural(manual));
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// Consolidate: fold release blocks that are the same rip split only by a tagging
// slip — a mis-tagged episode (e.g. one missing the subtitle, audio-codec or
// source tag its siblings carry) gets its own ReleaseKey and dangles from its
// season in a block of its own.
// --------------------------------------------------------------------------- //

/// Whether `import`/`merge` consolidate the entries they write (on by default;
/// `--no-consolidate` turns it off for one run to keep the raw grouping). The
/// standalone `consolidate` command ignores this and always folds.
static CONSOLIDATE: AtomicBool = AtomicBool::new(true);

fn set_consolidate(on: bool) {
    CONSOLIDATE.store(on, Ordering::Relaxed);
}

fn consolidate_enabled() -> bool {
    CONSOLIDATE.load(Ordering::Relaxed)
}

/// A release's descriptive attributes, split into scalars (one value) and tag
/// sets (many). The container is the bucket key, not part of this.
struct Spec {
    scalars: [Option<String>; 4], // source, resolution, vcodec, acodec
    sets: [BTreeSet<String>; 5],  // hdr, audio, subs, audio_description, subtitles_sdh
}

fn spec_of(r: &ReleaseOut) -> Spec {
    Spec {
        scalars: [r.source.clone(), r.resolution.clone(), r.vcodec.clone(), r.acodec.clone()],
        sets: [
            r.hdr.iter().cloned().collect(),
            r.audio.iter().cloned().collect(),
            r.subs.iter().cloned().collect(),
            r.audio_desc.iter().cloned().collect(),
            r.subs_sdh.iter().cloned().collect(),
        ],
    }
}

/// `b` is a refinement of (compatible with) accumulated spec `a`: no scalar
/// holds two different real values, and every tag set nests (one ⊆ the other).
/// A missing value (None/∅) is "unknown" and conflicts with nothing.
fn spec_compatible(a: &Spec, b: &Spec) -> bool {
    // A missing scalar is "unknown" and conflicts with nothing; only two
    // different real values clash. Every tag set must nest (one ⊆ the other).
    let scalars_ok = a.scalars.iter().zip(&b.scalars).all(|pair| match pair {
        (Some(x), Some(y)) => x == y,
        _ => true,
    });
    let sets_ok = a.sets.iter().zip(&b.sets).all(|(x, y)| x.is_subset(y) || y.is_subset(x));
    scalars_ok && sets_ok
}

/// True when the two specs carry exactly the same tags (order ignored).
fn spec_equal(a: &Spec, b: &Spec) -> bool {
    a.scalars == b.scalars && a.sets == b.sets
}

/// Grow `a` to the most-specific spec compatible with both (fill unknown scalars,
/// union the tag sets). Used only to track what a cluster has already committed
/// to, so two stragglers with conflicting tags never land in the same cluster.
fn spec_absorb(a: &mut Spec, b: &Spec) {
    for i in 0..4 {
        if a.scalars[i].is_none() {
            a.scalars[i] = b.scalars[i].clone();
        }
    }
    for i in 0..5 {
        for v in &b.sets[i] {
            a.sets[i].insert(v.clone());
        }
    }
}

/// Fold release blocks that are the same rip, split only because a straggling
/// episode was tagged differently (missing the subtitle/audio/codec/source tag
/// its siblings carry, or the same tags in another order). Within a season and
/// container, blocks are clustered greedily from the largest: a block joins a
/// cluster when its tags do not CONFLICT with the cluster (no field holds two
/// different real values) and its episodes are disjoint from it — so it is a
/// genuine gap-fill, not a second cut of the same episode or a different rip
/// that happens to be under-tagged. Blocks with genuinely conflicting tags are
/// left untouched for manual review. The surviving block keeps the metadata of
/// the MAJORITY block (the cluster seed, with the most episodes), so one lone
/// mis-tag never relabels a whole season. Movie (season-less) blocks are left as
/// they are. Returns (blocks removed, episodes rehomed).
///
/// Runs passes to a fixpoint: one greedy pass can leave a fold that only becomes
/// reachable once an earlier cluster has formed, so a single run is complete.
fn consolidate_releases(releases: &mut Vec<ReleaseOut>) -> (usize, usize) {
    let (mut blocks, mut eps) = (0usize, 0usize);
    loop {
        let (b, e) = consolidate_pass(releases);
        if b == 0 {
            break;
        }
        blocks += b;
        eps += e;
    }
    (blocks, eps)
}

fn consolidate_pass(releases: &mut Vec<ReleaseOut>) -> (usize, usize) {
    // Bucket release indices by (season, container), preserving first-seen order.
    let mut order: Vec<(Option<i64>, Option<String>)> = Vec::new();
    let mut buckets: HashMap<(Option<i64>, Option<String>), Vec<usize>> = HashMap::new();
    for (i, r) in releases.iter().enumerate() {
        if r.season.is_none() {
            continue;
        }
        let k = (r.season, r.container.clone());
        if !buckets.contains_key(&k) {
            order.push(k.clone());
        }
        buckets.entry(k).or_default().push(i);
    }

    let mut folded: HashMap<usize, ReleaseOut> = HashMap::new(); // first index -> merged block
    let mut drop_idx: BTreeSet<usize> = BTreeSet::new();
    let mut blocks_removed = 0usize;
    let mut eps_rehomed = 0usize;

    for k in &order {
        let idxs = &buckets[k];
        if idxs.len() < 2 {
            continue;
        }
        // Visit blocks largest-first; the first unused block seeds a cluster and
        // its metadata wins (the majority).
        let mut visit: Vec<usize> = (0..idxs.len()).collect();
        // Largest first (ties keep original order), so the biggest block seeds.
        visit.sort_by_key(|&a| (std::cmp::Reverse(releases[idxs[a]].links.len()), a));
        let mut used = vec![false; idxs.len()];

        for &seed in &visit {
            if used[seed] {
                continue;
            }
            used[seed] = true;
            let seed_idx = idxs[seed];
            let mut spec = spec_of(&releases[seed_idx]);
            let mut eps = episodes_of_links(&releases[seed_idx].links);
            let mut cluster = vec![seed_idx];

            for &pos in &visit {
                if used[pos] {
                    continue;
                }
                let r = &releases[idxs[pos]];
                let rspec = spec_of(r);
                let addable = if spec_equal(&spec, &rspec) {
                    true // identical tags: safe to fold regardless of episodes
                } else {
                    let reps = episodes_of_links(&r.links);
                    spec_compatible(&spec, &rspec)
                        && !eps.is_empty()
                        && !reps.is_empty()
                        && eps.is_disjoint(&reps)
                };
                if addable {
                    used[pos] = true;
                    spec_absorb(&mut spec, &rspec);
                    eps.extend(episodes_of_links(&r.links));
                    cluster.push(idxs[pos]);
                }
            }

            if cluster.len() < 2 {
                continue;
            }

            // Merged block: seed metadata, every member's links (deduped by hash,
            // episode-sorted), newest date. Emitted at the cluster's first index.
            let mut merged = releases[seed_idx].clone();
            let mut have: BTreeSet<String> = BTreeSet::new();
            let mut links: Vec<String> = Vec::new();
            for &ci in &cluster {
                for l in &releases[ci].links {
                    if have.insert(link_hash(l).unwrap_or_default()) {
                        links.push(l.clone());
                    }
                }
            }
            links.sort_by_key(|l| link_sort_key(l));
            merged.date = cluster.iter().filter_map(|&ci| releases[ci].date.clone()).max();
            eps_rehomed += links.len().saturating_sub(releases[seed_idx].links.len());
            merged.links = links;

            blocks_removed += cluster.len() - 1;
            let first = *cluster.iter().min().unwrap();
            folded.insert(first, merged);
            for &ci in &cluster {
                if ci != first {
                    drop_idx.insert(ci);
                }
            }
        }
    }

    if blocks_removed == 0 {
        return (0, 0);
    }

    // Rebuild preserving order: the first index of each cluster becomes the
    // merged block, the rest are dropped, everything else passes through.
    let mut out: Vec<ReleaseOut> = Vec::with_capacity(releases.len() - blocks_removed);
    for (i, r) in releases.iter().enumerate() {
        if let Some(m) = folded.get(&i) {
            out.push(m.clone());
        } else if !drop_idx.contains(&i) {
            out.push(r.clone());
        }
    }
    *releases = out;
    (blocks_removed, eps_rehomed)
}

/// `consolidate`: fold dangling release blocks (split only by an audio/subtitle
/// tag) back together across the catalog. Local only, no TMDB.
pub fn run_consolidate(args: ConsolidateArgs) -> Result<()> {
    let content_dir = resolve_content(&args.content)?;
    let mut fichas = 0usize;
    let mut total_blocks = 0usize;
    let mut total_eps = 0usize;

    for path in crate::collect_toml(&content_dir) {
        let (mtype, id) = match ficha_type_id(&path) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("  {} {e}", red("!"));
                continue;
            }
        };
        if mtype != "tv" {
            continue; // only series split by episode; movies have no seasons
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("  {} reading {}: {e}", red("!"), path.display());
                continue;
            }
        };
        let data: ExEntry = match toml::from_str(&text) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("  {} parsing {}: {e}", red("!"), path.display());
                continue;
            }
        };
        let note = data.note.clone();
        let tags = data.tags.clone();
        let mut releases: Vec<ReleaseOut> = data.releases.into_iter().map(flatten_release).collect();

        let (blocks, eps) = consolidate_releases(&mut releases);
        if blocks == 0 {
            continue;
        }
        if !args.dry_run {
            fs::write(&path, render_entry(&mtype, id as i64, &releases, &note, &tags))
                .with_context(|| format!("writing {}", path.display()))?;
        }
        fichas += 1;
        total_blocks += blocks;
        total_eps += eps;
        println!(
            "  {} {mtype}-{id}  {}",
            cyan("~"),
            dim(&format!("-{blocks} block(s), {eps} episode(s) rehomed"))
        );
    }

    println!(
        "\n{}: {} ficha(s) consolidated, {} block(s) folded, {} episode(s) rehomed{}",
        bold("consolidate"),
        cyan(&fichas.to_string()),
        total_blocks,
        total_eps,
        if args.dry_run { dim(" (dry run, nothing written)") } else { String::new() }
    );
    Ok(())
}

// --------------------------------------------------------------------------- //
// Terminal colour (honours NO_COLOR / FORCE_COLOR; off when stdout is not a TTY)
// --------------------------------------------------------------------------- //

static COLOR: LazyLock<bool> = LazyLock::new(|| {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if std::env::var_os("FORCE_COLOR").is_some() {
        return true;
    }
    io::stdout().is_terminal()
});

fn paint(s: &str, code: &str) -> String {
    if *COLOR {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}
fn bold(s: &str) -> String {
    paint(s, "1")
}
fn dim(s: &str) -> String {
    paint(s, "2")
}
fn red(s: &str) -> String {
    paint(s, "31")
}
fn green(s: &str) -> String {
    paint(s, "32")
}
fn yellow(s: &str) -> String {
    paint(s, "33")
}
fn cyan(s: &str) -> String {
    paint(s, "36")
}

fn prompt_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return String::new();
    }
    line.trim().to_string()
}

// --------------------------------------------------------------------------- //
// DB / content resolution
// --------------------------------------------------------------------------- //

fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUCIOD_DB_PATH") {
        return PathBuf::from(p);
    }
    if let Ok(base) = std::env::var("RUCIOD_BASE_DIR") {
        return Path::new(&base).join("rucio.db");
    }
    let xdg = std::env::var("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|_| {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share")
    });
    xdg.join("rucio").join("rucio.db")
}

fn first_existing(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|p| p.exists()).cloned()
}

fn resolve_db(explicit: &Option<String>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(absolute(p));
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let default = first_existing(&[default_db_path(), cwd.join("rucio.db")]);
    if !io::stdin().is_terminal() {
        return Ok(default.unwrap_or_else(default_db_path));
    }
    let hint = match &default {
        Some(d) => format!(" [{}]", d.display()),
        None => " (no database found nearby; type a path)".to_string(),
    };
    let ans = prompt_line(&format!("{}{}: ", bold("Rucio database"), dim(&hint)));
    if !ans.is_empty() {
        return Ok(absolute(&ans));
    }
    default.ok_or_else(|| anyhow::anyhow!("no database given"))
}

fn resolve_content(explicit: &Option<String>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(absolute(p));
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut candidates = Vec::new();
    if let Ok(cd) = std::env::var("CATALOG_DIR") {
        candidates.push(Path::new(&cd).join("content"));
    }
    candidates.push(cwd.join("content"));
    candidates.push(cwd.join("..").join("content"));
    let default = first_existing(&candidates);
    if !io::stdin().is_terminal() {
        return Ok(default.unwrap_or_else(|| candidates[0].clone()));
    }
    if let Some(d) = &default {
        let ans = prompt_line(&format!(
            "{}{}: ",
            bold("Content directory"),
            dim(&format!(" [{}]", d.display()))
        ));
        return Ok(if ans.is_empty() { d.clone() } else { absolute(&ans) });
    }
    let ans = prompt_line(&format!(
        "{}{}: ",
        bold("Content directory"),
        dim(" (none found; type a path to create)")
    ));
    if ans.is_empty() {
        bail!("no content directory given");
    }
    Ok(absolute(&ans))
}

/// Expand a leading `~` and make the path absolute (without touching the disk).
fn absolute(p: &str) -> PathBuf {
    let expanded = if let Some(rest) = p.strip_prefix("~/") {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest)
    } else {
        PathBuf::from(p)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().unwrap_or_default().join(expanded)
    }
}

// --------------------------------------------------------------------------- //
// File-name parsing
// --------------------------------------------------------------------------- //

const VIDEO_EXT: &[&str] = &["mkv", "mp4", "avi", "mpg", "mpeg", "m4v"];

// Episode markers, tried in order: `T2x18` (season-prefixed, as some rips write
// it), `s01e02`, then plain `1x05`. The `t` branch is matched first so the
// season digit is not mistaken for the leading boundary of a bare `NxNN`.
static EP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:(?:^|[^0-9a-z])t(\d{1,2})x(\d{2,3})|(?:^|[^0-9a-z])s(\d{1,2})e(\d{1,3})|(?:^|[^0-9a-z])(\d{1,2})x(\d{2,3}))",
    )
    .unwrap()
});
static YEAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(((?:19|20)\d{2})\)").unwrap());
// A season folder: `Temporada 1`, `Temp 1`, `Season 1`, `T1`, `T 1`.
static SEASON_DIR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:temporada|temp|season|t)\s*(\d{1,2})$").unwrap());
static RES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(2160p|1080p|720p|480p)\b").unwrap());
static YEAR_END_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\((\d{4})\)\s*$").unwrap());
static PARENS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\([^)]*\)").unwrap());
static NAME_IN_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[?&]name=([^&]*)").unwrap());
static HASH_IN_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"rucio:([0-9a-fA-F]{64})").unwrap());
static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(tv|movie)-(\d+)$").unwrap());
static NON_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

static RES_ALIASES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    vec![(Regex::new(r"(?i)\b(4k|uhd|2160)\b").unwrap(), "2160p")]
});

fn rx_list(pairs: &[(&'static str, &'static str)]) -> Vec<(Regex, &'static str)> {
    // Labels are &'static (string literals from the tables below).
    pairs
        .iter()
        .map(|(p, _)| Regex::new(p).unwrap())
        .zip(pairs.iter().map(|(_, l)| *l))
        .collect()
}

static SOURCES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    rx_list(&[
        (r"(?i)\bbd[\s._-]?remux\b", "BDRemux"),
        (r"(?i)\bweb[\s._-]?dl\b", "WEB-DL"),
        (r"(?i)\bweb[\s._-]?rip\b", "WEBRip"),
        (r"(?i)\bblu[\s._-]?ray\b", "BluRay"),
        (r"(?i)\bbd[\s._-]?rip\b", "BDRip"),
        (r"(?i)\bbr[\s._-]?rip\b", "BDRip"),
        (r"(?i)\bmicro[\s._-]?hd\b", "MicroHD"),
        (r"(?i)\bhd[\s._-]?rip\b", "HDRip"),
        (r"(?i)\bhdtv\b", "HDTV"),
        (r"(?i)\bdvd[\s._-]?rip\b", "DVDRip"),
        (r"(?i)\bhdit\b", "HDTV"),
        (r"(?i)\bweb\b", "WEB-DL"),
    ])
});
static VCODECS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    rx_list(&[
        (r"(?i)\b(x265|h\.?265|hevc)\b", "x265"),
        (r"(?i)\b(x264|h\.?264|avc)\b", "x264"),
        (r"(?i)\bav1\b", "AV1"),
        (r"(?i)\bvp9\b", "VP9"),
        (r"(?i)\b(xvid|divx)\b", "XviD"),
    ])
});
static ACODECS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    rx_list(&[
        (r"(?i)\beac3\b|\bdd\+|\bddp\b", "EAC3"),
        (r"(?i)\bdts[\s._-]?hd\b", "DTS-HD"),
        (r"(?i)\bdts[:._-]?x\b", "DTS:X"),
        (r"(?i)\bdts\b", "DTS"),
        (r"(?i)\bac3\b", "AC3"),
        (r"(?i)\baac\b", "AAC"),
        (r"(?i)\bflac\b", "FLAC"),
        (r"(?i)\bopus\b", "Opus"),
        (r"(?i)\bmp3\b", "MP3"),
    ])
});
static HDRS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    rx_list(&[
        (r"(?i)\bhdr10\+\b|\bhdr10plus\b", "HDR10+"),
        (r"(?i)\bhdr10\b", "HDR10"),
        (r"(?i)\b(dv|dovi|dolby[\s._-]?vision)\b", "DV"),
        (r"(?i)\bhlg\b", "HLG"),
        (r"(?i)\bhdr\b", "HDR10"),
    ])
});
static ATMOS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\batmos\b").unwrap());

fn res_rank(res: &Option<String>) -> i32 {
    match res.as_deref() {
        Some("2160p") => 0,
        Some("1080p") => 1,
        Some("720p") => 2,
        Some("480p") => 3,
        _ => 9,
    }
}

static LANGMAP: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    [
        ("spanish", "es-ES"), ("spa", "es-ES"), ("espanol", "es-ES"), ("castellano", "es-ES"),
        ("cast", "es-ES"), ("esp", "es-ES"),
        ("latino", "es-MX"), ("lat", "es-MX"),
        ("english", "en-US"), ("eng", "en-US"), ("ingles", "en-US"), ("en", "en-US"),
        ("japanese", "ja-JP"), ("jap", "ja-JP"), ("japones", "ja-JP"), ("jpn", "ja-JP"),
        ("catala", "ca-ES"), ("catalan", "ca-ES"), ("cat", "ca-ES"),
        ("frances", "fr-FR"), ("french", "fr-FR"), ("fra", "fr-FR"),
        ("aleman", "de-DE"), ("german", "de-DE"), ("deu", "de-DE"),
        ("italiano", "it-IT"), ("italian", "it-IT"), ("ita", "it-IT"),
        ("euskera", "eu-ES"), ("gallego", "gl-ES"),
    ]
    .into_iter()
    .collect()
});
const SUB_WORDS: &[&str] = &["sub", "subs", "subtitulos", "subtitles", "subtitulado"];

fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e).unwrap_or("").to_lowercase()
}

fn strip_accents(s: &str) -> String {
    s.nfkd().filter(|c| !(0x300..=0x36F).contains(&(*c as u32))).collect()
}

fn norm_title(s: &str) -> String {
    let s = strip_accents(s).to_lowercase();
    let s = NON_ALNUM.replace_all(&s, " ");
    WS_RE.replace_all(s.trim(), " ").to_string()
}

fn episode_of(name: &str) -> (Option<i64>, Option<i64>) {
    let Some(c) = EP_RE.captures(name) else {
        return (None, None);
    };
    // Group pairs match the EP_RE alternatives in order: TxNN, sNNeNN, NxNN.
    for (s, e) in [(1usize, 2usize), (3, 4), (5, 6)] {
        if let Some(sm) = c.get(s) {
            return (Some(sm.as_str().parse().unwrap()), Some(c[e].parse().unwrap()));
        }
    }
    (None, None)
}

fn clean_title(raw: &str) -> String {
    let t = raw.replace('.', " ").replace('_', " ");
    let t = WS_RE.replace_all(&t, " ");
    let t = t.trim_matches([' ', '-', ',', '.']);
    Regex::new(r"\s*-\s*$").unwrap().replace(t, "").trim().to_string()
}

// A token that cut_tech's boundary-anchored patterns miss because the source
// folder glues release tags together: a resolution-shaped token (`1080px264`,
// `720p`), a bare codec (`x265`), or an upper-case source/platform code.
static RES_SHAPED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\d{3,4}p").unwrap());
static CODEC_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[xh]26[45]$").unwrap());
static PLATFORM_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)web|amzn|dsnp|hmax|atvp|hulu|hdtv|dvb|bluray|blu-ray|hdrip|dvdrip").unwrap());
static SEASON_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{1,2}-\d{1,2}$").unwrap());
// Short platform/source codes written as a whole token (too short for the
// upper-case-count rule). Matched case-insensitively against the exact token.
const PLATFORM_CODES: &[&str] = &[
    "nf", "hd", "sd", "uhd", "filmin", "max", "sky", "movistar", "atresplayer", "atvp", "dsnp", "amzn", "hmax",
];

/// Drop a trailing run of release/platform tokens a show folder carries: a
/// resolution-shaped token (`1080px264`), a bare codec (`x265`), a season range
/// (`1-4`), a known short platform code (`NF`, `HD`), or an upper-case-dominant
/// token with a source word (`AMZNWEBDL`). Only the tail is trimmed and never to
/// empty, so a code that is itself a title word (`Sky Rojo`, `Max Headroom`) is
/// kept when it is not a trailing tag.
fn drop_tech_tail(s: &str) -> String {
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mut keep = toks.len();
    while keep > 1 {
        let tk = toks[keep - 1];
        let uppers = tk.chars().filter(|c| c.is_ascii_uppercase()).count();
        let is_tech = RES_SHAPED_RE.is_match(tk)
            || CODEC_TOKEN_RE.is_match(tk)
            || SEASON_RANGE_RE.is_match(tk)
            || PLATFORM_CODES.iter().any(|c| tk.eq_ignore_ascii_case(c))
            || (uppers >= 3 && PLATFORM_WORD_RE.is_match(tk));
        if is_tech {
            keep -= 1;
        } else {
            break;
        }
    }
    toks[..keep].join(" ")
}

fn cut_tech(seg: &str, hard: bool) -> String {
    let mut cut = seg.len();
    if let Some(m) = YEAR_RE.find(seg) {
        cut = cut.min(m.start());
    }
    if let Some(i) = seg.find('[') {
        cut = cut.min(i);
    }
    // A resolution or video codec never appears in a real title: always safe.
    let always: Vec<&Regex> = std::iter::once(&*RES_RE)
        .chain(RES_ALIASES.iter().map(|(r, _)| r))
        .chain(VCODECS.iter().map(|(r, _)| r))
        .collect();
    for rx in always {
        if let Some(m) = rx.find(seg) {
            cut = cut.min(m.start());
        }
    }
    if hard {
        if let Some(i) = seg.find('(') {
            cut = cut.min(i);
        }
        for (rx, _) in SOURCES.iter() {
            if let Some(m) = rx.find(seg) {
                cut = cut.min(m.start());
            }
        }
    }
    seg[..cut].to_string()
}

fn title_from_filename(name: &str) -> String {
    let base = name.rsplit_once('.').map(|(b, _)| b).unwrap_or(name);
    if let Some(m) = EP_RE.find(base) {
        if m.start() > 0 {
            return clean_title(&cut_tech(&base[..m.start()], false));
        }
        return clean_title(&cut_tech(&base[m.end()..], true));
    }
    clean_title(&cut_tech(base, false))
}

#[derive(Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Release {
    resolution: Option<String>,
    source: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    hdr: Vec<String>,
    container: String,
    audio: Vec<String>,
    subs: Vec<String>,
}

fn first_match<'a>(pairs: &'a [(Regex, &'a str)], name: &str) -> Option<String> {
    pairs.iter().find(|(r, _)| r.is_match(name)).map(|(_, l)| l.to_string())
}

fn parse_release(name: &str) -> Release {
    let mut res = RES_RE.captures(name).map(|c| c[1].to_lowercase());
    if res.is_none() {
        for (rx, val) in RES_ALIASES.iter() {
            if rx.is_match(name) {
                res = Some(val.to_string());
                break;
            }
        }
    }
    let mut acodec = first_match(&ACODECS, name);
    if let Some(a) = &acodec {
        if ATMOS_RE.is_match(name) {
            acodec = Some(format!("{a} Atmos"));
        }
    }
    let mut hdr = Vec::new();
    for (rx, v) in HDRS.iter() {
        if rx.is_match(name) && !hdr.contains(&v.to_string()) {
            hdr.push(v.to_string());
        }
    }
    let (audio, subs) = parse_langs(name);
    Release {
        resolution: res,
        source: first_match(&SOURCES, name),
        vcodec: first_match(&VCODECS, name),
        acodec,
        hdr,
        container: ext_of(name),
        audio,
        subs,
    }
}

fn parse_langs(name: &str) -> (Vec<String>, Vec<String>) {
    let base = name.rsplit_once('.').map(|(b, _)| b).unwrap_or(name);
    let lowered = strip_accents(base).to_lowercase();
    let tokens = Regex::new(r"[.\s_\-\[\]()/]+").unwrap();
    let mut audio: Vec<String> = Vec::new();
    let mut subs: Vec<String> = Vec::new();
    let mut generic_sub = false;
    for tok in tokens.split(&lowered) {
        if tok.is_empty() {
            continue;
        }
        if SUB_WORDS.contains(&tok) {
            generic_sub = true;
            continue;
        }
        if tok.ends_with("subs") || tok.ends_with("sub") {
            let stem = if tok.ends_with("subs") { &tok[..tok.len() - 4] } else { &tok[..tok.len() - 3] };
            if let Some(code) = LANGMAP.get(stem) {
                if !subs.contains(&code.to_string()) {
                    subs.push(code.to_string());
                }
                continue;
            }
        }
        if let Some(code) = LANGMAP.get(tok) {
            if !audio.contains(&code.to_string()) {
                audio.push(code.to_string());
            }
        }
    }
    if generic_sub && subs.is_empty() {
        subs = vec!["es-ES".to_string()];
    }
    (audio, subs)
}

// --------------------------------------------------------------------------- //
// Grouping shared files into works
// --------------------------------------------------------------------------- //

#[derive(Clone, Serialize, Deserialize)]
struct FileRec {
    hash: String,
    name: String,
    size: i64,
    added_at: i64,
    season: Option<i64>,
    episode: Option<i64>,
    rel: Release,
}

#[derive(Serialize, Deserialize)]
struct Work {
    media_type: String,
    title: String,
    year: Option<String>,
    files: Vec<FileRec>,
    #[serde(default)]
    warnings: BTreeSet<String>,
}

impl Work {
    fn seasons(&self) -> Vec<i64> {
        let mut s: Vec<i64> = self.files.iter().filter_map(|f| f.season).collect();
        s.sort_unstable();
        s.dedup();
        s
    }
    fn newest(&self) -> i64 {
        self.files.iter().map(|f| f.added_at).max().unwrap_or(0)
    }
}

/// On-disk envelope for the offline link hand-off (`--export` / `--from-works`):
/// the parsed works with their links and release details, before any TMDB
/// resolution. Lets a contributor without a TMDB credential extract links from a
/// Rucio DB and pass them to someone who finishes the import.
const WORKS_FORMAT_VERSION: u32 = 1;
const WORKS_FILE_KIND: &str = "tordo-links";
const BUNDLE_FILE_KIND: &str = "tordo-bundle";
const BUNDLE_FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct WorksFile {
    #[serde(default)]
    kind: String,
    version: u32,
    works: Vec<Work>,
}

/// Write a links file (`extract`): the grouped works as one minified JSON file,
/// compact and easy to hand off. Returns (works, links).
fn write_works_file(path: &str, works: Vec<Work>) -> Result<(usize, usize)> {
    let doc = WorksFile { kind: WORKS_FILE_KIND.into(), version: WORKS_FORMAT_VERSION, works };
    fs::write(path, serde_json::to_string(&doc)?)?;
    let links: usize = doc.works.iter().map(|w| w.files.len()).sum();
    Ok((doc.works.len(), links))
}

/// On-disk envelope for a portable entry bundle (`import --to-file` / `merge`):
/// the content entries as verbatim TOML text, so every field round-trips. Just
/// minified JSON — no extra dependencies.
#[derive(Serialize, Deserialize)]
struct BundleFile {
    #[serde(default)]
    kind: String,
    version: u32,
    entries: Vec<BundleEntry>,
}

#[derive(Serialize, Deserialize)]
struct BundleEntry {
    /// Path relative to the content root, e.g. "tv/tv-1396.toml".
    path: String,
    content: String,
}

/// Parse an entries bundle into (key, TOML text) pairs to merge, entirely in
/// memory (no temp files). Points the user at `import --from-links-file` for a
/// links file. The key comes from the entry's file name, so a crafted `path`
/// cannot escape the base — merge only ever writes under base/<subdir>/.
fn bundle_inputs(file: &Path) -> Result<Vec<((String, i64), String)>> {
    let text = fs::read_to_string(file)
        .with_context(|| red(&format!("error: cannot read bundle file: {}", file.display())))?;
    let kind = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(String::from))
        .unwrap_or_default();
    if kind == WORKS_FILE_KIND {
        bail!(red(&format!(
            "error: {} is a links file, not an entries bundle.\n       resolve it first with `tordo import --from-links-file`.",
            file.display()
        )));
    }
    let doc: BundleFile = serde_json::from_str(&text)
        .with_context(|| red(&format!("error: not a valid entries bundle: {}", file.display())))?;
    if doc.version != BUNDLE_FORMAT_VERSION {
        bail!(red(&format!(
            "error: bundle version {} is not supported (expected {BUNDLE_FORMAT_VERSION}).",
            doc.version
        )));
    }
    let id_re = Regex::new(r"^(tv|movie)-(\d+)\.toml$").unwrap();
    let mut out = Vec::new();
    for e in doc.entries {
        let fname = Path::new(&e.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(c) = id_re.captures(&fname) {
            out.push(((c[1].to_string(), c[2].parse().unwrap()), e.content));
        }
    }
    Ok(out)
}

/// Load works from a `--export` file, dropping files already linked in this
/// catalog (and works thereby left empty), so a re-import stays idempotent.
fn load_works_file(path: &str, linked: &BTreeSet<String>) -> Result<Vec<Work>> {
    let text = fs::read_to_string(path)
        .with_context(|| red(&format!("error: cannot read links file: {path}")))?;
    let kind = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(String::from))
        .unwrap_or_default();
    if kind == BUNDLE_FILE_KIND {
        bail!(red(&format!(
            "error: {path} is a entries bundle, not a links file.\n       merge it with `tordo merge <catalog>/content {path}`."
        )));
    }
    let doc: WorksFile = serde_json::from_str(&text)
        .with_context(|| red(&format!("error: not a valid links file: {path}")))?;
    if doc.version != WORKS_FORMAT_VERSION {
        bail!(red(&format!(
            "error: works file version {} is not supported (expected {WORKS_FORMAT_VERSION}).",
            doc.version
        )));
    }
    let mut works = doc.works;
    for w in &mut works {
        w.files.retain(|f| !linked.contains(&f.hash));
    }
    works.retain(|w| !w.files.is_empty());
    Ok(works)
}

type Row = (String, String, i64, String, i64); // hash, name, size, path, added_at

fn path_parts(path: &str) -> Vec<String> {
    // Split on both separators: a Rucio daemon on Windows stores backslash paths
    // (e.g. `M:\Series AB\Show\Temporada 1\ep.mkv`), and a POSIX one slashes.
    path.split(['/', '\\']).filter(|p| !p.is_empty()).map(|s| s.to_string()).collect()
}

fn norm_comp(s: &str) -> String {
    strip_accents(s).to_lowercase().trim().to_string()
}

static ROLE_KEYWORDS: LazyLock<Vec<(&'static str, Vec<&'static str>)>> = LazyLock::new(|| {
    vec![
        ("series", vec!["series", "serie", "tv", "show", "shows", "tvshows", "tvseries", "seriestv"]),
        ("movies", vec!["peliculas", "pelicula", "pelis", "peli", "movies", "movie", "films", "film", "cine"]),
        ("mixed", vec!["complete", "completo", "completos", "completado", "descargas", "downloads", "download",
                       "incoming", "temp", "varios", "mixed", "torrents", "emule", "finished", "done", "unsorted"]),
    ]
});
const ROLES: [&str; 3] = ["series", "movies", "mixed"];

/// (role, keyword_index). Overrides (longest prefix wins) first, then directory
/// names against ROLE_KEYWORDS, else "mixed".
fn classify_path(parts: &[String], overrides: &[(Vec<String>, String)]) -> (String, Option<usize>) {
    for (pref, role) in overrides {
        if !pref.is_empty() && parts.len() >= pref.len() && &parts[..pref.len()] == pref.as_slice() {
            return (role.clone(), Some(pref.len() - 1));
        }
    }
    let comps = &parts[..parts.len().saturating_sub(1)];
    for (i, comp) in comps.iter().enumerate() {
        let c = norm_comp(comp);
        for (role, kws) in ROLE_KEYWORDS.iter() {
            if kws.contains(&c.as_str()) {
                return (role.to_string(), Some(i));
            }
        }
    }
    for (i, comp) in comps.iter().enumerate() {
        let toks: BTreeSet<String> = Regex::new(r"[^a-z0-9]+")
            .unwrap()
            .split(&norm_comp(comp))
            .filter(|t| !t.is_empty())
            .map(|s| s.to_string())
            .collect();
        for (role, kws) in ROLE_KEYWORDS.iter() {
            if kws.iter().any(|k| toks.contains(*k)) {
                return (role.to_string(), Some(i));
            }
        }
    }
    ("mixed".to_string(), None)
}

fn zone_dir(parts: &[String], kw_idx: Option<usize>) -> String {
    let n = kw_idx.map(|i| i + 1).unwrap_or(1);
    format!("/{}", parts[..n.min(parts.len())].join("/"))
}

struct BuildOut {
    works: Vec<Work>,
    skipped_linked: usize,
    skipped_nonvideo: usize,
    skipped_ignored: usize,
    role_dirs: HashMap<String, BTreeSet<String>>,
}

fn build_works(rows: &[Row], linked: &BTreeSet<String>, overrides: &[(Vec<String>, String)]) -> BuildOut {
    let mut works: Vec<Work> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut skipped_linked = 0;
    let mut skipped_nonvideo = 0;
    let mut skipped_ignored = 0;
    let mut role_dirs: HashMap<String, BTreeSet<String>> = HashMap::new();

    for (h, name, size, path, added_at) in rows {
        if !VIDEO_EXT.contains(&ext_of(name).as_str()) {
            skipped_nonvideo += 1;
            continue;
        }
        if linked.contains(h) {
            skipped_linked += 1;
            continue;
        }
        let parts = path_parts(path);
        if parts.is_empty() {
            continue;
        }
        let (role, kw_idx) = classify_path(&parts, overrides);
        role_dirs.entry(role.clone()).or_default().insert(zone_dir(&parts, kw_idx));
        // A directory marked "skip" holds neither films nor series: drop its
        // files without grouping or reviewing them.
        if role == "skip" {
            skipped_ignored += 1;
            continue;
        }
        let (mut season, mut episode) = episode_of(name);
        let rel = parse_release(name);

        let (key, media_type, title, year): (String, &str, String, Option<String>);
        if role == "series" {
            let mut show: Option<String> = None;
            if let Some(ki) = kw_idx {
                if ki + 1 <= parts.len().saturating_sub(2) {
                    show = Some(parts[ki + 1].clone());
                    // Season from any folder between the show and the file: the
                    // layout is `Show\Temporada N\ep` but a quality subfolder
                    // (`Show\x265\Temporada N\ep`) may sit in between. A named
                    // season folder is authoritative over the filename.
                    for comp in &parts[ki + 2..parts.len().saturating_sub(1)] {
                        if let Some(c) = SEASON_DIR_RE.captures(comp) {
                            season = Some(c[1].parse().unwrap());
                            break;
                        }
                    }
                }
            }
            if let Some(show) = show {
                // Show folders carry release tags (`Show WEB-DL 1080p x265 [ES]`):
                // drop them so the title is searchable on TMDB.
                let show = show.trim_start_matches(['#', ' ']);
                let yr = YEAR_RE
                    .captures(show)
                    .or_else(|| YEAR_END_RE.captures(show))
                    .map(|c| c[1].to_string());
                let base = cut_tech(show, true);
                let base = drop_tech_tail(&base);
                let base = Regex::new(r"(?i)\s+T\d+\s*$").unwrap().replace(&base, "");
                let t = clean_title(&base);
                let n = norm_title(&t);
                key = format!("tv\t{}", if n.is_empty() { format!("folder:{}", parts[..parts.len() - 1].join("/")) } else { n });
                (media_type, title, year) = ("tv", t, yr);
            } else {
                let mut t = title_from_filename(name);
                if t.is_empty() {
                    t = clean_title(&parts[parts.len() - 2]);
                }
                let yr = YEAR_RE.captures(name).map(|c| c[1].to_string());
                let n = norm_title(&t);
                key = format!("tv\t{}", if n.is_empty() { format!("folder:{}", parts[..parts.len() - 1].join("/")) } else { n });
                (media_type, title, year) = ("tv", t, yr);
            }
        } else if role == "movies" {
            let t = title_from_filename(name);
            let yr = YEAR_RE.captures(name).map(|c| c[1].to_string());
            key = format!("movie\t{}\t{}", norm_title(&t), yr.clone().unwrap_or_default());
            (media_type, title, year) = ("movie", t, yr);
            season = None;
            episode = None;
        } else if season.is_some() {
            let mut t = title_from_filename(name);
            if t.is_empty() && parts.len() >= 2 {
                let folder = Regex::new(r"\s*\(\d{4}\)\s*$").unwrap().replace(&parts[parts.len() - 2], "").to_string();
                let folder = Regex::new(r"(?i)\s+T\d+\s*$").unwrap().replace(&folder, "").to_string();
                t = clean_title(&folder);
            }
            let yr = YEAR_RE.captures(name).map(|c| c[1].to_string());
            let n = norm_title(&t);
            key = format!("tv\t{}", if n.is_empty() { format!("folder:{}", parts[..parts.len() - 1].join("/")) } else { n });
            (media_type, title, year) = ("tv", t, yr);
        } else {
            let t = title_from_filename(name);
            let yr = YEAR_RE.captures(name).map(|c| c[1].to_string());
            key = format!("movie\t{}\t{}", norm_title(&t), yr.clone().unwrap_or_default());
            (media_type, title, year) = ("movie", t, yr);
        }

        let idx = match index.get(&key) {
            Some(&i) => {
                let w = &mut works[i];
                if w.year.is_none() && year.is_some() {
                    w.year = year.clone();
                }
                if !title.is_empty() && title.len() > w.title.len() {
                    w.title = title.clone();
                }
                i
            }
            None => {
                works.push(Work {
                    media_type: media_type.to_string(),
                    title: title.clone(),
                    year: year.clone(),
                    files: Vec::new(),
                    warnings: BTreeSet::new(),
                });
                index.insert(key.clone(), works.len() - 1);
                works.len() - 1
            }
        };

        let w = &mut works[idx];
        if norm_title(&w.title).is_empty() {
            w.warnings.insert("empty-title".to_string());
        }
        if w.media_type == "movie" && w.year.is_none() {
            w.warnings.insert("no-year".to_string());
        }
        w.files.push(FileRec {
            hash: h.clone(),
            name: name.clone(),
            size: *size,
            added_at: *added_at,
            season: if w.media_type == "tv" { season } else { None },
            episode,
            rel,
        });
    }

    BuildOut { works, skipped_linked, skipped_nonvideo, skipped_ignored, role_dirs }
}

fn detect_libraries(rows: &[Row], linked: &BTreeSet<String>, overrides: &[(Vec<String>, String)]) -> Vec<(String, String, usize)> {
    let mut libs: HashMap<String, (String, usize)> = HashMap::new();
    for (h, name, _size, path, _added) in rows {
        if !VIDEO_EXT.contains(&ext_of(name).as_str()) || linked.contains(h) {
            continue;
        }
        let parts = path_parts(path);
        if parts.is_empty() {
            continue;
        }
        let (role, kw_idx) = classify_path(&parts, overrides);
        let zd = zone_dir(&parts, kw_idx);
        let e = libs.entry(zd).or_insert((role, 0));
        e.1 += 1;
    }
    let mut out: Vec<(String, String, usize)> = libs.into_iter().map(|(zd, (r, c))| (zd, r, c)).collect();
    out.sort_by(|a, b| {
        role_index(&a.1).cmp(&role_index(&b.1)).then(a.0.cmp(&b.0))
    });
    out
}

fn role_index(role: &str) -> usize {
    ROLES.iter().position(|r| *r == role).unwrap_or(99)
}

fn confirm_libraries(libs: &[(String, String, usize)]) -> HashMap<String, String> {
    println!(
        "{} {}1=series 2=movies 3=mixed 4=skip:",
        bold("Detected libraries"),
        dim("— press Enter to accept each, or type ")
    );
    let mut chosen = HashMap::new();
    for (zd, role, count) in libs {
        let ans = prompt_line(&format!(
            "  [{}] {}  {}  > ",
            cyan(&format!("{role:6}")),
            bold(zd),
            dim(&format!("({count} files)"))
        ));
        let role = match ans.as_str() {
            "1" | "2" | "3" => ROLES[ans.parse::<usize>().unwrap() - 1].to_string(),
            "4" | "s" | "x" => "skip".to_string(),
            _ => role.clone(),
        };
        chosen.insert(zd.clone(), role);
    }
    println!();
    chosen
}

// --------------------------------------------------------------------------- //
// TMDB resolution
// --------------------------------------------------------------------------- //

/// Stable FNV-1a hash, rendered as 16 hex chars, used to name one search-cache
/// file per query. Stable across runs and machines, unlike the std hasher.
fn hash_key(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

struct Tmdb {
    key: Option<String>,
    token: Option<String>,
    lang: String,
    /// Base `cache/search` directory; each query is memoized in its own
    /// `search/<movies|tv>/<hash>.json` file so concurrent imports from
    /// different machines add files instead of rewriting one shared blob.
    cache_dir: PathBuf,
    /// Within-run memo so the same title is not re-read or re-queried twice.
    memo: HashMap<String, Vec<Value>>,
}

impl Tmdb {
    fn new(key: Option<String>, token: Option<String>, lang: String, cache_dir: PathBuf) -> Self {
        Tmdb { key, token, lang, cache_dir, memo: HashMap::new() }
    }

    fn cache_file(&self, media_type: &str, ck: &str) -> PathBuf {
        self.cache_dir.join(subdir(media_type)).join(format!("{}.json", hash_key(ck)))
    }

    fn search(&mut self, media_type: &str, title: &str, year: &Option<String>) -> Vec<Value> {
        // The language is part of the key: results are localized, and different
        // users may import under different languages into the same catalog.
        let ck = format!("{media_type}\t{title}\t{}\t{}", year.clone().unwrap_or_default(), self.lang);
        if let Some(v) = self.memo.get(&ck) {
            return v.clone();
        }
        let path = self.cache_file(media_type, &ck);
        if let Ok(s) = fs::read_to_string(&path) {
            // Guard against the (astronomically rare) hash collision: only trust
            // a file whose stored key matches the one we are looking up.
            if let Ok(doc) = serde_json::from_str::<Value>(&s) {
                if doc.get("key").and_then(|k| k.as_str()) == Some(ck.as_str()) {
                    let results = doc.get("results").and_then(|r| r.as_array()).cloned().unwrap_or_default();
                    self.memo.insert(ck, results.clone());
                    return results;
                }
            }
        }
        let mut url = format!(
            "https://api.themoviedb.org/3/search/{media_type}?language={}&query={}&include_adult=false",
            pct_encode(&self.lang),
            pct_encode(title),
        );
        if self.token.is_none() {
            if let Some(k) = &self.key {
                url.push_str(&format!("&api_key={}", pct_encode(k)));
            }
        }
        if let Some(y) = year {
            let field = if media_type == "movie" { "year" } else { "first_air_date_year" };
            url.push_str(&format!("&{field}={y}"));
        }
        let results = self.get(&url);
        self.save(&path, &ck, &results);
        self.memo.insert(ck, results.clone());
        std::thread::sleep(Duration::from_millis(300));
        results
    }

    fn save(&self, path: &Path, ck: &str, results: &[Value]) {
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        let doc = json!({ "key": ck, "results": results });
        if let Ok(s) = serde_json::to_string_pretty(&doc) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, s).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    fn get(&self, url: &str) -> Vec<Value> {
        for attempt in 0..3 {
            let mut req = minreq::get(url).with_header("Accept", "application/json");
            if let Some(t) = &self.token {
                req = req.with_header("Authorization", format!("Bearer {t}"));
            }
            match req.send() {
                Ok(resp) => {
                    if let Ok(body) = resp.as_str() {
                        if let Ok(v) = serde_json::from_str::<Value>(body) {
                            return v.get("results").and_then(|r| r.as_array()).cloned().unwrap_or_default();
                        }
                    }
                }
                Err(e) => {
                    if attempt == 2 {
                        eprintln!("  ! TMDB request failed: {e}");
                        return Vec::new();
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1500 * (attempt + 1)));
        }
        Vec::new()
    }
}

fn result_title(media_type: &str, r: &Value) -> (String, String, String) {
    let g = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    if media_type == "movie" {
        (g("title"), g("original_title"), g("release_date").chars().take(4).collect())
    } else {
        (g("name"), g("original_name"), g("first_air_date").chars().take(4).collect())
    }
}

fn sim(a: &str, b: &str) -> f64 {
    SequenceMatcher::new(a, b).ratio() as f64
}

struct Scored {
    score: f64,
    sim: f64,
    ry: String,
    r: Value,
}

fn score_results(media_type: &str, results: &[Value], title: &str, year: &Option<String>) -> Vec<Scored> {
    let nt = norm_title(title);
    let mut scored: Vec<Scored> = results
        .iter()
        .map(|r| {
            let (t, ot, ry) = result_title(media_type, r);
            let simv = sim(&nt, &norm_title(&t)).max(sim(&nt, &norm_title(&ot)));
            let mut s = simv;
            if let (Some(y), false) = (year, ry.is_empty()) {
                let yi: i64 = y.parse().unwrap_or(0);
                let ryi: i64 = ry.parse().unwrap_or(0);
                if ryi == yi {
                    s += 0.3;
                } else if (ryi - yi).abs() == 1 {
                    s += 0.1;
                } else {
                    s -= 0.15;
                }
            }
            Scored { score: s, sim: simv, ry, r: r.clone() }
        })
        .collect();
    scored.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    scored
}

#[derive(Clone)]
struct Candidate {
    id: i64,
    title: String,
    year: String,
    score: f64,
    sim: f64,
}

struct Resolution {
    id: Option<i64>,
    confident: bool,
    reason: String,
    candidates: Vec<Candidate>,
}

fn resolve(media_type: &str, work: &Work, tmdb: &mut Tmdb) -> Resolution {
    let mut queries = vec![work.title.clone()];
    let stripped = PARENS_RE.replace_all(&work.title, "").trim().to_string();
    if !stripped.is_empty() && stripped != work.title {
        queries.push(stripped);
    }
    let mut results: Vec<Value> = Vec::new();
    let mut used_q = work.title.clone();
    'outer: for q in &queries {
        let years: Vec<Option<String>> = if work.year.is_some() {
            vec![work.year.clone(), None]
        } else {
            vec![None]
        };
        for yr in years {
            results = tmdb.search(media_type, q, &yr);
            if !results.is_empty() {
                used_q = q.clone();
                break 'outer;
            }
        }
    }
    if results.is_empty() {
        return Resolution { id: None, confident: false, reason: "no-results".into(), candidates: vec![] };
    }
    let scored = score_results(media_type, &results, &used_q, &work.year);
    let cands: Vec<Candidate> = scored
        .iter()
        .take(4)
        .map(|s| Candidate {
            id: s.r.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            title: result_title(media_type, &s.r).0,
            year: s.ry.clone(),
            score: (s.score * 100.0).round() / 100.0,
            sim: (s.sim * 100.0).round() / 100.0,
        })
        .collect();
    let best = &scored[0];
    let mut confident = best.sim >= 0.6;
    let mut reason = if confident { "" } else { "low-similarity" }.to_string();
    if confident && scored.len() > 1 && (best.score - scored[1].score) < 0.15 && best.sim < 0.85 {
        confident = false;
        reason = "ambiguous".into();
    }
    if let (Some(y), false) = (&work.year, best.ry.is_empty()) {
        if best.ry.parse::<i64>().ok() != y.parse::<i64>().ok() {
            confident = false;
            reason = "year-mismatch".into();
        }
    }
    Resolution {
        id: best.r.get("id").and_then(|v| v.as_i64()),
        confident,
        reason,
        candidates: cands,
    }
}

// --------------------------------------------------------------------------- //
// TOML emission
// --------------------------------------------------------------------------- //

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rucio_link(h: &str, name: &str, size: i64) -> String {
    format!("rucio:{h}?name={}&size={size}", pct_encode(name))
}

fn link_hash(link: &str) -> Option<String> {
    HASH_IN_LINK.captures(link).map(|c| c[1].to_lowercase())
}

fn link_name(link: &str) -> String {
    NAME_IN_LINK.captures(link).map(|c| pct_decode(&c[1])).unwrap_or_default()
}

fn episodes_of_links(links: &[String]) -> BTreeSet<i64> {
    links.iter().filter_map(|l| episode_of(&link_name(l)).1).collect()
}

fn link_sort_key(link: &str) -> (i64, String) {
    (episode_of(&link_name(link)).1.unwrap_or(0), link_name(link))
}

#[derive(Clone)]
struct ReleaseOut {
    season: Option<i64>,
    header: Option<String>,
    note: Option<String>,
    source: Option<String>,
    resolution: Option<String>,
    hdr: Vec<String>,
    container: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    date: Option<String>,
    ripper: Option<String>,
    origin: Option<String>,
    audio: Vec<String>,
    audio_desc: Vec<String>,
    subs: Vec<String>,
    subs_sdh: Vec<String>,
    links: Vec<String>,
}

fn release_date(files: &[FileRec], mode: DateMode) -> String {
    let secs = match mode {
        DateMode::Today => now_secs(),
        DateMode::Added => files.iter().map(|f| f.added_at).max().unwrap_or(0),
    };
    date_str(secs)
}

fn build_releases(work: &Work, mode: DateMode) -> Vec<ReleaseOut> {
    // Group by release spec, preserving first-seen order (like Python's ordered
    // dict), then a STABLE sort by the display key keeps ties in that order.
    let mut order: Vec<ReleaseKey> = Vec::new();
    let mut groups: HashMap<ReleaseKey, Vec<FileRec>> = HashMap::new();
    for f in &work.files {
        let k = release_key(&work.media_type, f);
        if !groups.contains_key(&k) {
            order.push(k.clone());
        }
        groups.entry(k).or_default().push(f.clone());
    }
    let mut entries: Vec<(ReleaseKey, Vec<FileRec>)> =
        order.into_iter().map(|k| { let files = groups.remove(&k).unwrap(); (k, files) }).collect();
    entries.sort_by(|a, b| {
        let ka = &a.0;
        let kb = &b.0;
        (ka.season.unwrap_or(0), res_rank(&ka.resolution), ka.source.clone().unwrap_or_default())
            .cmp(&(kb.season.unwrap_or(0), res_rank(&kb.resolution), kb.source.clone().unwrap_or_default()))
    });
    let mut out: Vec<ReleaseOut> = entries
        .into_iter()
        .map(|(key, mut files)| {
            files.sort_by(|a, b| {
                (a.episode.unwrap_or(0), a.name.clone()).cmp(&(b.episode.unwrap_or(0), b.name.clone()))
            });
            let rel = &files[0].rel;
            ReleaseOut {
                season: key.season,
                header: None,
                note: None,
                source: rel.source.clone(),
                resolution: rel.resolution.clone(),
                hdr: rel.hdr.clone(),
                container: Some(rel.container.clone()),
                vcodec: rel.vcodec.clone(),
                acodec: rel.acodec.clone(),
                date: Some(release_date(&files, mode)),
                ripper: None,
                origin: None,
                audio: rel.audio.clone(),
                audio_desc: Vec::new(),
                subs: rel.subs.clone(),
                subs_sdh: Vec::new(),
                links: files.iter().map(|f| rucio_link(&f.hash, &f.name, f.size)).collect(),
            }
        })
        .collect();
    // Fold any episode split off into its own block by a tagging slip, so a
    // fresh import produces consolidated entries in one pass (unless the run
    // asked for the raw grouping).
    if consolidate_enabled() {
        consolidate_releases(&mut out);
    }
    out
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ReleaseKey {
    season: Option<i64>,
    source: Option<String>,
    resolution: Option<String>,
    vcodec: Option<String>,
    acodec: Option<String>,
    container: String,
    hdr: Vec<String>,
    audio: Vec<String>,
    subs: Vec<String>,
}

fn release_key(media_type: &str, f: &FileRec) -> ReleaseKey {
    ReleaseKey {
        season: if media_type == "tv" { f.season } else { None },
        source: f.rel.source.clone(),
        resolution: f.rel.resolution.clone(),
        vcodec: f.rel.vcodec.clone(),
        acodec: f.rel.acodec.clone(),
        container: f.rel.container.clone(),
        hdr: f.rel.hdr.clone(),
        audio: f.rel.audio.clone(),
        subs: f.rel.subs.clone(),
    }
}

fn release_sig(r: &ReleaseOut) -> (Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Vec<String>, Vec<String>, Vec<String>) {
    (r.season, r.source.clone(), r.resolution.clone(), r.vcodec.clone(), r.acodec.clone(), r.container.clone(), r.hdr.clone(), r.audio.clone(), r.subs.clone())
}

fn toml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn toml_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|i| toml_str(i)).collect::<Vec<_>>().join(", "))
}

fn render_release(r: &ReleaseOut) -> String {
    let mut out = vec!["[[releases]]".to_string()];
    if let Some(s) = r.season {
        out.push(format!("season      = {s}"));
    }
    if let Some(h) = &r.header {
        out.push(format!("header      = {}", toml_str(h)));
    }
    if let Some(n) = &r.note {
        out.push(format!("note        = {}", toml_str(n)));
    }
    if let Some(v) = &r.source {
        out.push(format!("source      = {}", toml_str(v)));
    }
    if let Some(v) = &r.resolution {
        out.push(format!("resolution  = {}", toml_str(v)));
    }
    if !r.hdr.is_empty() {
        out.push(format!("hdr         = {}", toml_list(&r.hdr)));
    }
    if let Some(v) = &r.container {
        out.push(format!("container   = {}", toml_str(v)));
    }
    if let Some(v) = &r.vcodec {
        out.push(format!("codec.video = {}", toml_str(v)));
    }
    if let Some(v) = &r.acodec {
        out.push(format!("codec.audio = {}", toml_str(v)));
    }
    if let Some(d) = &r.date {
        out.push(format!("date        = {d}"));
    }
    if let Some(v) = &r.ripper {
        out.push(format!("ripper      = {}", toml_str(v)));
    }
    if let Some(v) = &r.origin {
        out.push(format!("origin      = {}", toml_str(v)));
    }
    if !r.audio.is_empty() {
        out.push(format!("language.audio     = {}", toml_list(&r.audio)));
    }
    if !r.audio_desc.is_empty() {
        out.push(format!("language.audio_description = {}", toml_list(&r.audio_desc)));
    }
    if !r.subs.is_empty() {
        out.push(format!("language.subtitles = {}", toml_list(&r.subs)));
    }
    if !r.subs_sdh.is_empty() {
        out.push(format!("language.subtitles_sdh     = {}", toml_list(&r.subs_sdh)));
    }
    let links = r.links.iter().map(|l| format!("  {}", toml_str(l))).collect::<Vec<_>>().join(",\n");
    out.push(format!("links = [\n{links},\n]"));
    out.join("\n")
}

fn render_entry(media_type: &str, tmdb_id: i64, releases: &[ReleaseOut], note: &Option<String>, tags: &[String]) -> String {
    let mut head = vec![format!("type = \"{media_type}\""), format!("id   = {tmdb_id}")];
    if let Some(n) = note {
        head.push(format!("note = {}", toml_str(n)));
    }
    if !tags.is_empty() {
        head.push(format!("tags = {}", toml_list(tags)));
    }
    let blocks: Vec<String> = releases.iter().map(render_release).collect();
    format!("{}\n\n{}\n", head.join("\n"), blocks.join("\n\n"))
}

// Existing-entry parsing for merge.
#[derive(Deserialize, Default)]
struct ExCodec {
    video: Option<String>,
    audio: Option<String>,
}
#[derive(Deserialize, Default)]
struct ExLang {
    #[serde(default)]
    audio: Vec<String>,
    #[serde(default)]
    audio_description: Vec<String>,
    #[serde(default)]
    subtitles: Vec<String>,
    #[serde(default)]
    subtitles_sdh: Vec<String>,
}
#[derive(Deserialize)]
struct ExRelease {
    season: Option<i64>,
    header: Option<String>,
    note: Option<String>,
    source: Option<String>,
    resolution: Option<String>,
    #[serde(default)]
    hdr: Vec<String>,
    container: Option<String>,
    #[serde(default)]
    codec: ExCodec,
    date: Option<toml::value::Datetime>,
    ripper: Option<String>,
    origin: Option<String>,
    #[serde(default)]
    language: ExLang,
    #[serde(default)]
    links: Vec<String>,
}
#[derive(Deserialize)]
struct ExEntry {
    #[serde(rename = "type")]
    media_type: Option<String>,
    note: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    releases: Vec<ExRelease>,
}

fn flatten_release(r: ExRelease) -> ReleaseOut {
    ReleaseOut {
        season: r.season,
        header: r.header,
        note: r.note,
        source: r.source,
        resolution: r.resolution,
        hdr: r.hdr,
        container: r.container,
        vcodec: r.codec.video,
        acodec: r.codec.audio,
        date: r.date.map(|d| d.to_string()),
        ripper: r.ripper,
        origin: r.origin,
        audio: r.language.audio,
        audio_desc: r.language.audio_description,
        subs: r.language.subtitles,
        subs_sdh: r.language.subtitles_sdh,
        links: r.links,
    }
}

// --------------------------------------------------------------------------- //
// Dates (UTC, dependency-free)
// --------------------------------------------------------------------------- //

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn date_str(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn datetime_str(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let s = secs.rem_euclid(86400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

// --------------------------------------------------------------------------- //
// Driver
// --------------------------------------------------------------------------- //

pub(crate) fn subdir(media_type: &str) -> &'static str {
    match media_type {
        "tv" => "tv",
        "movie" => "movies",
        _ => "",
    }
}

fn entry_path(content_dir: &Path, media_type: &str, tmdb_id: i64, existing_paths: &HashMap<(String, i64), PathBuf>) -> PathBuf {
    if let Some(p) = existing_paths.get(&(media_type.to_string(), tmdb_id)) {
        return p.clone();
    }
    content_dir.join(subdir(media_type)).join(format!("{media_type}-{tmdb_id}.toml"))
}

struct Existing {
    linked: BTreeSet<String>,
    ids: BTreeSet<(String, i64)>,
    paths: HashMap<(String, i64), PathBuf>,
}

fn load_existing(content_dir: &Path) -> Existing {
    let mut e = Existing { linked: BTreeSet::new(), ids: BTreeSet::new(), paths: HashMap::new() };
    if !content_dir.is_dir() {
        return e;
    }
    let id_re = Regex::new(r"^(tv|movie)-(\d+)\.toml$").unwrap();
    let mut stack = vec![content_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            if !fname.ends_with(".toml") {
                continue;
            }
            if let Some(c) = id_re.captures(&fname) {
                let key = (c[1].to_string(), c[2].parse().unwrap());
                e.ids.insert(key.clone());
                e.paths.insert(key, path.clone());
            }
            if let Ok(text) = fs::read_to_string(&path) {
                for cap in HASH_IN_LINK.captures_iter(&text) {
                    e.linked.insert(cap[1].to_lowercase());
                }
            }
        }
    }
    e
}

fn read_rows(db_path: &Path) -> Result<Vec<Row>> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", db_path.display()))?;
    let mut stmt = conn
        .prepare("SELECT lower(hex(root_hash)), name, size, path, added_at FROM shared_files")
        .map_err(|e| anyhow::anyhow!("cannot read 'shared_files' from {}: {e}\n       is this a Rucio database?", db_path.display()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?))
        })?
        .collect::<rusqlite::Result<Vec<Row>>>()?;
    Ok(rows)
}

struct Record {
    work_idx: usize,
    status: String, // write | merge | doubtful
    media_type: String,
    title: String,
    year: Option<String>,
    tmdb_id: Option<i64>,
    reason: String,
    candidates: Vec<Candidate>,
    files: usize,
    seasons: Vec<i64>,
    warnings: Vec<String>,
    added_links: Option<usize>,
    target: Option<String>,
}

/// An entry held in memory for `--to-file`, rendered to TOML only when the bundle
/// is written.
struct MemEntry {
    media_type: String,
    note: Option<String>,
    tags: Vec<String>,
    releases: Vec<ReleaseOut>,
}

/// Where resolved entries go. A normal import writes straight into the catalog's
/// content dir (incremental: only touched files change). `--to-file` keeps them
/// in memory and packs a bundle at the end — no content dir, no temp files. The
/// loop and the doubtful review drive it the same way regardless; only this I/O
/// differs, so the merge/render/review logic is written once.
enum Sink {
    Dir { content_dir: PathBuf, ids: BTreeSet<(String, i64)>, paths: HashMap<(String, i64), PathBuf> },
    Mem(BTreeMap<(String, i64), MemEntry>),
}

impl Sink {
    /// Whether an entry for this (type, id) already exists (in the catalog for a
    /// dir sink, or already produced this run).
    fn contains(&self, key: &(String, i64)) -> bool {
        match self {
            Sink::Dir { ids, .. } => ids.contains(key),
            Sink::Mem(m) => m.contains_key(key),
        }
    }

    /// Reserve an id without writing it — used in --dry-run so a later work with
    /// the same id previews as a merge.
    fn reserve(&mut self, key: (String, i64)) {
        if let Sink::Dir { ids, .. } = self {
            ids.insert(key);
        }
    }

    /// Create a new entry from a resolved work.
    fn write(&mut self, media_type: &str, tmdb_id: i64, work: &Work, mode: DateMode) -> Result<()> {
        match self {
            Sink::Dir { content_dir, ids, paths } => {
                let path = entry_path(content_dir, media_type, tmdb_id, paths);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, render_entry(media_type, tmdb_id, &build_releases(work, mode), &None, &[]))?;
                paths.insert((media_type.to_string(), tmdb_id), path);
                ids.insert((media_type.to_string(), tmdb_id));
            }
            Sink::Mem(m) => {
                m.insert(
                    (media_type.to_string(), tmdb_id),
                    MemEntry {
                        media_type: media_type.to_string(),
                        note: None,
                        tags: Vec::new(),
                        releases: build_releases(work, mode),
                    },
                );
            }
        }
        Ok(())
    }

    /// Fold a work's links into the existing entry; returns the links added.
    fn merge(&mut self, media_type: &str, tmdb_id: i64, work: &Work, mode: DateMode) -> Result<usize> {
        match self {
            Sink::Dir { content_dir, paths, .. } => {
                let path = entry_path(content_dir, media_type, tmdb_id, paths);
                let data: ExEntry = toml::from_str(&fs::read_to_string(&path)?)?;
                let mtype = data.media_type.unwrap_or_else(|| media_type.to_string());
                let note = data.note;
                let tags = data.tags;
                let mut releases: Vec<ReleaseOut> = data.releases.into_iter().map(flatten_release).collect();
                let added = merge_into(&mut releases, build_releases(work, mode));
                if added > 0 {
                    fs::write(&path, render_entry(&mtype, tmdb_id, &releases, &note, &tags))?;
                }
                Ok(added)
            }
            Sink::Mem(m) => {
                let e = m
                    .get_mut(&(media_type.to_string(), tmdb_id))
                    .expect("merge on a missing in-memory entry");
                Ok(merge_into(&mut e.releases, build_releases(work, mode)))
            }
        }
    }

    /// Consume a memory sink and write its entries as a minified bundle file.
    fn into_bundle(self, out: &str) -> Result<usize> {
        let Sink::Mem(map) = self else {
            unreachable!("into_bundle on a non-memory sink");
        };
        let mut entries: Vec<BundleEntry> = map
            .into_iter()
            .map(|((mtype, id), e)| BundleEntry {
                path: format!("{}/{mtype}-{id}.toml", subdir(&mtype)),
                content: render_entry(&e.media_type, id, &e.releases, &e.note, &e.tags),
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let doc = BundleFile { kind: BUNDLE_FILE_KIND.into(), version: BUNDLE_FORMAT_VERSION, entries };
        fs::write(out, serde_json::to_string(&doc)?)?;
        Ok(doc.entries.len())
    }
}

/// Fold the incoming releases into `releases`, adding only links whose hash is
/// not already present. A TV release with no overlapping episode numbers folds
/// into the matching same-spec release (bumping its date); otherwise it becomes
/// a new block, keeping its own metadata. Returns the number of links added.
fn merge_into(releases: &mut Vec<ReleaseOut>, incoming: Vec<ReleaseOut>) -> usize {
    let mut have: BTreeSet<String> =
        releases.iter().flat_map(|r| r.links.iter().filter_map(|l| link_hash(l))).collect();
    let mut added = 0usize;
    for nr in incoming {
        let new_links: Vec<String> = nr
            .links
            .iter()
            .filter(|l| link_hash(l).map(|h| !have.contains(&h)).unwrap_or(false))
            .cloned()
            .collect();
        if new_links.is_empty() {
            continue;
        }
        for l in &new_links {
            if let Some(h) = link_hash(l) {
                have.insert(h);
            }
        }
        added += new_links.len();

        let mut target: Option<usize> = None;
        if nr.season.is_some() {
            let new_eps = episodes_of_links(&new_links);
            if !new_eps.is_empty() {
                for (i, er) in releases.iter().enumerate() {
                    if release_sig(er) == release_sig(&nr) && episodes_of_links(&er.links).is_disjoint(&new_eps) {
                        target = Some(i);
                        break;
                    }
                }
            }
        }
        if let Some(i) = target {
            let mut merged = releases[i].links.clone();
            merged.extend(new_links);
            merged.sort_by(|a, b| link_sort_key(a).cmp(&link_sort_key(b)));
            releases[i].links = merged;
            releases[i].date = [releases[i].date.clone(), nr.date.clone()].into_iter().flatten().max();
        } else {
            let mut block = nr.clone();
            block.links = new_links;
            releases.push(block);
        }
    }
    // A new link whose tags differ from its siblings (a mis-tag) lands in a
    // block of its own above; fold those back in so merge leaves the entry
    // consolidated in the same pass. Never drops a link; `added` is unaffected.
    if added > 0 && consolidate_enabled() {
        consolidate_releases(releases);
    }
    added
}

const DEFAULT_SIM: f64 = 0.85;
const DEFAULT_GAP: f64 = 0.10;

fn default_choice(cands: &[Candidate]) -> Option<usize> {
    if cands.len() == 1 {
        return Some(0);
    }
    if cands.len() >= 2 && cands[0].sim >= DEFAULT_SIM && cands[0].sim - cands[1].sim >= DEFAULT_GAP {
        return Some(0);
    }
    None
}

fn parse_id(s: &str, default_type: &str) -> Option<(String, i64)> {
    let s = s.trim().to_lowercase();
    if let Some(c) = ID_RE.captures(&s) {
        return Some((c[1].to_string(), c[2].parse().unwrap()));
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return Some((default_type.to_string(), s.parse().unwrap()));
    }
    None
}

/// Persistent search-cache directory for `import --to-file`, which builds the
/// bundle in memory and so has no catalog cache of its own. Reuse an
/// existing catalog's cache when one is given (via --content or CATALOG_DIR) so
/// prior lookups are shared; otherwise fall back to a per-user cache. Either way
/// it survives across runs, so an interrupted export resumes without re-querying
/// TMDB.
fn to_file_cache_dir(content: &Option<String>) -> PathBuf {
    if let Some(c) = content {
        return absolute(c).parent().unwrap_or(Path::new(".")).join("cache").join("search");
    }
    if let Some(cd) = std::env::var_os("CATALOG_DIR") {
        return Path::new(&cd).join("cache").join("search");
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        // No HOME/XDG (rare): a hidden dir in the current directory, never /tmp.
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("tordo").join("search")
}

pub fn run(args: ImportArgs) -> Result<()> {
    set_consolidate(!args.no_consolidate);
    // Mutually exclusive inputs: --from-links-file reads an already-parsed file,
    // so there is nothing to extract.
    if args.from_links_file.is_some() && args.export.is_some() {
        bail!(red("error: --from-links-file and extract cannot be combined."));
    }
    if args.to_file.is_some() && (args.plan || args.dry_run) {
        bail!(red("error: --to-file needs a real import; not compatible with --plan/--dry-run."));
    }

    // --to-file keeps entries in memory and packs a bundle at the end (no content
    // dir, no temp files); a normal import writes straight into the catalog's
    // content dir. Resolve the content dir only for the latter.
    let content_dir: Option<PathBuf> = if args.to_file.is_some() {
        None
    } else {
        Some(resolve_content(&args.content)?)
    };
    let existing = match &content_dir {
        Some(d) => load_existing(d),
        None => Existing { linked: BTreeSet::new(), ids: BTreeSet::new(), paths: HashMap::new() },
    };
    if content_dir.is_some() {
        println!(
            "Existing entries: {} ({} links already covered)",
            bold(&existing.ids.len().to_string()),
            existing.linked.len()
        );
    }

    // Obtain the works either from a links file (the offline hand-off) or by
    // parsing a Rucio database.
    let mut works = if let Some(path) = &args.from_links_file {
        let works = load_works_file(path, &existing.linked)?;
        let tv = works.iter().filter(|w| w.media_type == "tv").count();
        println!(
            "{}  ({tv} series, {} films)\n",
            bold(&format!("Works from {path}: {}", works.len())),
            works.len() - tv
        );
        works
    } else {
        // Fail fast: resolve and validate the database before doing any work.
        let db = resolve_db(&args.db)?;
        if !db.exists() {
            bail!(red(&format!(
                "error: database not found: {}\n       pass --db PATH (e.g. the Rucio daemon's rucio.db).",
                db.display()
            )));
        }
        let rows = read_rows(&db).map_err(|e| anyhow::anyhow!(red(&format!("error: {e}"))))?;

        let mut overrides: Vec<(Vec<String>, String)> = Vec::new();
        for p in &args.series {
            overrides.push((path_parts(p), "series".into()));
        }
        for p in &args.movies {
            overrides.push((path_parts(p), "movies".into()));
        }
        for p in &args.mixed {
            overrides.push((path_parts(p), "mixed".into()));
        }
        for p in &args.skip {
            overrides.push((path_parts(p), "skip".into()));
        }
        overrides.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

        // --plan and --export are offline previews: never prompt for libraries.
        let offline = args.plan || args.export.is_some();
        let interactive = !args.auto && !offline && !args.dry_run && io::stdin().is_terminal();
        if interactive {
            let chosen = confirm_libraries(&detect_libraries(&rows, &existing.linked, &overrides));
            for (zd, r) in chosen {
                overrides.push((path_parts(&zd), r));
            }
            overrides.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        }

        let BuildOut { works, skipped_linked, skipped_nonvideo, skipped_ignored, role_dirs } =
            build_works(&rows, &existing.linked, &overrides);

        if !interactive {
            println!("{}", bold("Detected libraries") + &dim(" (override with --series/--movies/--mixed/--skip DIR):"));
            for role in ["series", "movies", "mixed", "skip"] {
                if let Some(dirs) = role_dirs.get(role) {
                    for d in dirs {
                        println!("  {} {d}", cyan(&format!("{role:7}")));
                    }
                }
            }
            println!();
        }

        let tv = works.iter().filter(|w| w.media_type == "tv").count();
        println!(
            "DB rows: {} | skipped (already linked): {skipped_linked} | skipped (non-video): {skipped_nonvideo} | ignored (skip dirs): {skipped_ignored}",
            rows.len()
        );
        println!(
            "{}  ({tv} series, {} films)\n",
            bold(&format!("New works to import: {}", works.len())),
            works.len() - tv
        );
        works
    };

    works.sort_by(|a, b| b.newest().cmp(&a.newest()));
    if args.limit > 0 {
        works.truncate(args.limit);
    }

    if args.plan {
        let mut plan = Vec::new();
        for w in &works {
            let ss = w.seasons();
            let flag: Vec<&String> = w.warnings.iter().collect();
            let flag_str = flag.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            println!(
                "[{}] {:?} ({}) files={} seasons={} {}",
                cyan(&format!("{:5}", w.media_type)),
                w.title,
                w.year.clone().unwrap_or_else(|| "?".into()),
                w.files.len(),
                seasons_str(&ss),
                yellow(&flag_str)
            );
            plan.push(json!({
                "type": w.media_type, "title": w.title, "year": w.year,
                "files": w.files.len(), "seasons": ss, "warnings": w.warnings.iter().collect::<Vec<_>>(),
            }));
        }
        if let Some(path) = &args.report {
            fs::write(path, serde_json::to_string_pretty(&plan)?)?;
            println!("\n{}{}{}", bold("Plan: "), absolute(path).display(), dim(" (offline, nothing imported)"));
        }
        return Ok(());
    }

    // extract: write the parsed works (links + release details) for someone else
    // to finish with --from-links-file. Offline, no TMDB.
    if let Some(path) = &args.export {
        let (works_n, links) = write_works_file(path, works)?;
        println!(
            "\n{}{} ({works_n} works, {links} links){}",
            bold("Extracted: "),
            absolute(path).display(),
            dim(" — resolve with `tordo import --from-links-file`.")
        );
        return Ok(());
    }

    // Real import (DB or works file): a TMDB credential is required.
    if args.tmdb_key.is_none() && args.tmdb_token.is_none() {
        bail!(red(
            "error: no TMDB credential. Set TMDB_READ_TOKEN (v4) or TMDB_API_KEY (v3),\n       pass --tmdb-token/--tmdb-key, or use --plan for an offline preview."
        ));
    }

    // The search cache (title -> TMDB id, no TTL) must be PERSISTENT so an
    // interrupted run resumes without re-querying TMDB. A normal import uses the
    // catalog's own cache/search next to content/. --to-file has no catalog, so
    // point its cache at a stable place: the catalog's cache when one is given
    // (via --content/CATALOG_DIR), else a per-user cache.
    let cache_dir = match &content_dir {
        Some(d) => d.parent().unwrap_or(Path::new(".")).join("cache").join("search"),
        None => to_file_cache_dir(&args.content),
    };
    let mut tmdb = Tmdb::new(args.tmdb_key.clone(), args.tmdb_token.clone(), args.lang.clone(), cache_dir);
    if args.dry_run {
        println!("{}: querying TMDB, writing no .toml files.\n", yellow(&bold("DRY RUN")));
    }

    // Entries go to the catalog's content dir (a normal import) or to memory to be
    // packed into a bundle (--to-file). Both paths drive the same loop below.
    let mut sink = match &content_dir {
        Some(d) => Sink::Dir { content_dir: d.clone(), ids: existing.ids, paths: existing.paths },
        None => Sink::Mem(BTreeMap::new()),
    };

    let mut records: Vec<Record> = Vec::new();
    let total = works.len();
    for (idx, w) in works.iter().enumerate() {
        let res = resolve(&w.media_type, w, &mut tmdb);
        let mut status = "doubtful".to_string();
        if let (Some(id), true) = (res.id, res.confident) {
            status = if sink.contains(&(w.media_type.clone(), id)) { "merge" } else { "write" }.to_string();
        }
        let target = res.id.map(|id| format!("{}/{}-{id}.toml", subdir(&w.media_type), w.media_type));
        let mut rec = Record {
            work_idx: idx,
            status: status.clone(),
            media_type: w.media_type.clone(),
            title: w.title.clone(),
            year: w.year.clone(),
            tmdb_id: res.id,
            reason: res.reason.clone(),
            candidates: res.candidates.clone(),
            files: w.files.len(),
            seasons: w.seasons(),
            warnings: w.warnings.iter().cloned().collect(),
            added_links: None,
            target,
        };
        // One line per work, counter-prefixed, so progress is visible through
        // the whole run (including doubtful ones, which keeps it monotonic).
        let prog = dim(&format!("[{}/{total}]", idx + 1));
        if status == "write" {
            let id = res.id.unwrap();
            if args.dry_run {
                sink.reserve((w.media_type.clone(), id));
                println!("{prog} {} {}  {:?}", dim("~ would write"), green(&format!("{}-{id}", w.media_type)), w.title);
            } else {
                sink.write(&w.media_type, id, w, args.date)?;
                println!("{prog} {} {}-{id}  {:?} ({} files)", green("+"), w.media_type, w.title, w.files.len());
            }
        } else if status == "merge" {
            let id = res.id.unwrap();
            if args.dry_run {
                rec.added_links = Some(w.files.len());
                println!("{prog} {} {}  +{} links  {:?}", dim("~ would merge"), cyan(&format!("{}-{id}", w.media_type)), w.files.len(), w.title);
            } else {
                let n = sink.merge(&w.media_type, id, w, args.date)?;
                rec.added_links = Some(n);
                println!("{prog} {} merge  {}-{id}  {}  {:?}", cyan("^"), w.media_type, cyan(&format!("+{n} links")), w.title);
            }
        } else {
            println!("{prog} {} {:?}{}", yellow("?"), w.title, dim(" (doubtful)"));
        }
        records.push(rec);
    }

    let count = |s: &str| records.iter().filter(|r| r.status == s).count();
    let verb = if args.dry_run { "would write" } else { "written" };
    println!(
        "\n{verb}: {} | merged into existing: {} | doubtful: {}",
        green(&count("write").to_string()),
        cyan(&count("merge").to_string()),
        yellow(&count("doubtful").to_string())
    );

    if !args.auto && !args.dry_run && io::stdin().is_terminal() {
        review(&mut records, &works, args.date, &mut sink)?;
    }

    if let Some(path) = &args.report {
        write_report(path, &records, &works, &args)?;
        println!("\n{}{}", bold("Report: "), absolute(path).display());
    } else if args.dry_run {
        println!("{}", dim("\n(nothing written; pass --report PATH [--report-format json] to save a detailed report)"));
    }
    if !args.dry_run {
        if let Some(out) = &args.to_file {
            let n = sink.into_bundle(out)?;
            println!("\n{}{} ({n} entries)", bold("Bundle: "), absolute(out).display());
            println!("{}", dim("Hand it to a maintainer to fold in with `tordo merge`."));
        } else {
            println!("Review the new content/*.toml, then rebuild with `tordo generate`.");
        }
    }
    Ok(())
}

fn seasons_str(ss: &[i64]) -> String {
    if ss.is_empty() {
        "-".to_string()
    } else {
        format!("{ss:?}")
    }
}

fn human_size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn review(records: &mut [Record], works: &[Work], mode: DateMode, sink: &mut Sink) -> Result<()> {
    let doubtful: Vec<usize> = records.iter().enumerate().filter(|(_, r)| r.status == "doubtful").map(|(i, _)| i).collect();
    if doubtful.is_empty() {
        return Ok(());
    }
    println!("{}{}", bold("\n--- Doubtful works: review "), dim("(TMDB ids at https://www.themoviedb.org)"));
    for ri in doubtful {
        let (w, cands, reason) = {
            let r = &records[ri];
            let w = &works[r.work_idx];
            let cands: Vec<Candidate> = r.candidates.iter().take(9).cloned().collect();
            (w, cands, r.reason.clone())
        };
        let mut media_type = w.media_type.clone();
        let dflt = default_choice(&cands);
        println!(
            "\n[{}] {} ({})  files={} seasons={}  reason={}",
            cyan(&media_type),
            bold(&format!("{:?}", w.title)),
            w.year.clone().unwrap_or_else(|| "?".into()),
            w.files.len(),
            seasons_str(&w.seasons()),
            yellow(&reason)
        );
        // Show a sample of the actual shared files so the user can recognise
        // the work from the real names, not just the (possibly wrong) title.
        const SAMPLE: usize = 4;
        for f in w.files.iter().take(SAMPLE) {
            let tag = match (f.season, f.episode) {
                (Some(s), Some(e)) => format!("S{s:02}E{e:02} · "),
                (None, Some(e)) => format!("E{e:02} · "),
                _ => String::new(),
            };
            println!("     {} {}  {}", dim("·"), f.name, dim(&format!("[{tag}{}]", human_size(f.size))));
        }
        if w.files.len() > SAMPLE {
            println!("     {}", dim(&format!("… +{} more files", w.files.len() - SAMPLE)));
        }
        for (i, c) in cands.iter().enumerate() {
            let mark = if dflt == Some(i) { format!("  {}", green("<- Enter")) } else { String::new() };
            println!(
                "   {}) {} ({})  id={}  score={}{mark}",
                bold(&(i + 1).to_string()),
                c.title,
                if c.year.is_empty() { "?" } else { &c.year },
                green(&c.id.to_string()),
                c.score
            );
            // The clickable TMDB page, so the user can confirm the match.
            println!("      {}", dim(&format!("https://www.themoviedb.org/{media_type}/{}", c.id)));
        }
        let enter = match dflt {
            Some(d) => format!("Enter={}", d + 1),
            None if cands.is_empty() => "Enter=skip".to_string(),
            None => "Enter re-asks".to_string(),
        };
        let mut segs: Vec<String> = Vec::new();
        if !cands.is_empty() {
            segs.push(format!("pick [{}]", if cands.len() == 1 { "1".to_string() } else { format!("1-{}", cands.len()) }));
        }
        segs.extend(["<id> or tv-<id>", "i=enter id", "s=skip", "q=quit"].map(String::from));
        let prompt = dim(&format!("   {} ({enter}): ", segs.join(", ")));

        let mut chosen: Option<(String, i64)> = None;
        loop {
            let ans = prompt_line(&prompt).to_lowercase();
            if ans == "q" {
                return Ok(());
            }
            if ans == "s" {
                break;
            }
            if ans.is_empty() {
                if let Some(d) = dflt {
                    chosen = Some((media_type.clone(), cands[d].id));
                    break;
                }
                if cands.is_empty() {
                    break;
                }
                println!("{}", dim("   no default here — choose a number, enter a TMDB id, or s to skip"));
                continue;
            }
            if ans == "i" {
                let sub = prompt_line(&dim("     TMDB id (number, or tv-<id> / movie-<id>): "));
                if let Some(c) = parse_id(&sub, &media_type) {
                    chosen = Some(c);
                    break;
                }
                println!("{}", dim("   not a valid id"));
                continue;
            }
            if let Some(rest) = ans.strip_prefix('i') {
                if let Some(c) = parse_id(rest, &media_type) {
                    chosen = Some(c);
                    break;
                }
            }
            if let Ok(n) = ans.parse::<usize>() {
                if n <= 9 {
                    if n >= 1 && n <= cands.len() {
                        chosen = Some((media_type.clone(), cands[n - 1].id));
                        break;
                    }
                    println!("{}", dim(&format!("   there is no option {n}")));
                    continue;
                }
            }
            if let Some(c) = parse_id(&ans, &media_type) {
                chosen = Some(c);
                break;
            }
            println!("{}", dim("   invalid — try again"));
        }
        let Some((ctype, cid)) = chosen else { continue };
        media_type = ctype.clone();
        // Build a work clone with the possibly-corrected media type for rendering.
        let mut cw = clone_work(&works[records[ri].work_idx]);
        cw.media_type = ctype.clone();
        records[ri].media_type = ctype.clone();
        records[ri].tmdb_id = Some(cid);
        records[ri].target = Some(format!("{}/{}-{cid}.toml", subdir(&ctype), ctype));
        if sink.contains(&(ctype.clone(), cid)) {
            records[ri].status = "merge".into();
            let n = sink.merge(&ctype, cid, &cw, mode)?;
            records[ri].added_links = Some(n);
            println!("  {} merge  {ctype}-{cid}  {}  {:?}", cyan("^"), cyan(&format!("+{n} links")), cw.title);
        } else {
            sink.write(&ctype, cid, &cw, mode)?;
            records[ri].status = "write".into();
            println!("  {} {ctype}-{cid}  {:?} ({} files)", green("+"), cw.title, cw.files.len());
        }
    }
    Ok(())
}

fn clone_work(w: &Work) -> Work {
    Work {
        media_type: w.media_type.clone(),
        title: w.title.clone(),
        year: w.year.clone(),
        files: w.files.clone(),
        warnings: w.warnings.clone(),
    }
}

fn releases_json(releases: &[ReleaseOut]) -> Value {
    Value::Array(
        releases
            .iter()
            .map(|r| {
                json!({
                    "season": r.season, "date": r.date,
                    "source": r.source, "resolution": r.resolution,
                    "hdr": r.hdr, "container": r.container,
                    "codec": {"video": r.vcodec, "audio": r.acodec},
                    "language": {
                        "audio": r.audio,
                        "audio_description": r.audio_desc,
                        "subtitles": r.subs,
                        "subtitles_sdh": r.subs_sdh,
                    },
                    "links": r.links,
                })
            })
            .collect(),
    )
}

fn write_report(path: &str, records: &[Record], works: &[Work], args: &ImportArgs) -> Result<()> {
    if matches!(args.report_format, ReportFormat::Json) {
        let mut works_json = Vec::new();
        for rec in records {
            let mut d = json!({
                "status": rec.status, "type": rec.media_type, "title": rec.title,
                "year": rec.year, "tmdb_id": rec.tmdb_id, "reason": rec.reason,
                "files": rec.files, "seasons": rec.seasons, "warnings": rec.warnings,
                "added_links": rec.added_links,
                "candidates": rec.candidates.iter().map(|c| json!({
                    "id": c.id, "title": c.title, "year": c.year, "score": c.score, "sim": c.sim
                })).collect::<Vec<_>>(),
                "target": rec.target,
            });
            if let Some(_id) = rec.tmdb_id {
                let rels = build_releases(&works[rec.work_idx], args.date);
                let updated = rels.iter().filter_map(|r| r.date.clone()).max();
                d["updated"] = json!(updated);
                d["releases"] = releases_json(&rels);
            }
            works_json.push(d);
        }
        let summary = json!({
            "write": records.iter().filter(|r| r.status == "write").count(),
            "merge": records.iter().filter(|r| r.status == "merge").count(),
            "doubtful": records.iter().filter(|r| r.status == "doubtful").count(),
            "total": records.len(),
        });
        let doc = json!({
            "generated": datetime_str(now_secs()),
            "dry_run": args.dry_run,
            "summary": summary,
            "works": works_json,
        });
        fs::write(path, serde_json::to_string_pretty(&doc)?)?;
        return Ok(());
    }

    let group = |s: &str| records.iter().filter(|r| r.status == s).collect::<Vec<_>>();
    let head = if args.dry_run { "Would write" } else { "Written" };
    let mhead = if args.dry_run { "Would merge" } else { "Merged" };
    let mut lines = vec![
        "# Rucio DB import report".to_string(),
        format!("# generated {}{}", datetime_str(now_secs()), if args.dry_run { "  (DRY RUN)" } else { "" }),
        String::new(),
    ];
    let w = group("write");
    lines.push(format!("## {head} — new entries ({})", w.len()));
    for r in &w {
        lines.push(format!("  {}\t{} ({})\t{} files", r.target.clone().unwrap_or_default(), r.title, r.year.clone().unwrap_or_else(|| "?".into()), r.files));
    }
    lines.push(String::new());
    let e = group("merge");
    lines.push(format!("## {mhead} — links added to an existing entry ({})", e.len()));
    for r in &e {
        lines.push(format!("  {}\t{} ({})\t+{} links", r.target.clone().unwrap_or_default(), r.title, r.year.clone().unwrap_or_else(|| "?".into()), r.added_links.unwrap_or(0)));
    }
    lines.push(String::new());
    let d = group("doubtful");
    lines.push(format!("## Doubtful, NOT imported ({})", d.len()));
    for r in &d {
        let cs = r.candidates.iter().map(|c| format!("{} ({}) id={}", c.title, if c.year.is_empty() { "?" } else { &c.year }, c.id)).collect::<Vec<_>>().join("; ");
        lines.push(format!("  [{}] {} ({})  reason={}", r.media_type, r.title, r.year.clone().unwrap_or_else(|| "?".into()), r.reason));
        lines.push(format!("      files={} seasons={}  candidates: {}", r.files, seasons_str(&r.seasons), if cs.is_empty() { "none".to_string() } else { cs }));
    }
    fs::write(path, lines.join("\n") + "\n")?;
    Ok(())
}

// --------------------------------------------------------------------------- //
// `tordo merge` — merge one content directory into another
// --------------------------------------------------------------------------- //

#[derive(Args)]
pub struct MergeArgs {
    /// Base content directory; new links and entries are added here, in place.
    /// May be empty or not exist yet (it is created), so a bundle can bootstrap a
    /// fresh catalog.
    pub base: String,
    /// What to merge on top: a content directory, OR a bundle file written by
    /// `tordo import --to-file`.
    pub other: String,
    /// Show what would change, write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not consolidate split release blocks in touched entries — fold in the
    /// new links but leave the raw grouping. By default a new link tagged
    /// differently from its siblings is merged back into their block.
    #[arg(long)]
    pub no_consolidate: bool,
}

pub fn run_merge(args: MergeArgs) -> Result<()> {
    set_consolidate(!args.no_consolidate);
    let base_dir = absolute(&args.base);
    let other_input = absolute(&args.other);

    // The OTHER side becomes a list of (key, TOML text) in memory, from a bundle
    // file or a content directory — no temp files either way.
    let others = if other_input.is_file() {
        bundle_inputs(&other_input)?
    } else if other_input.is_dir() {
        let e = load_existing(&other_input);
        let mut v = Vec::with_capacity(e.paths.len());
        for (key, path) in e.paths {
            let content = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            v.push((key, content));
        }
        v
    } else {
        bail!(red(&format!("error: content to merge not found: {}", other_input.display())))
    };

    merge_entries(&base_dir, others, args.dry_run)
}

/// Fold entries (each a (type, id) key plus its TOML text) into `base_dir` by
/// link hash — from a content directory or a bundle, all in memory. The base may
/// be empty or missing (created on write), so this also bootstraps a catalog.
fn merge_entries(base_dir: &Path, mut others: Vec<((String, i64), String)>, dry_run: bool) -> Result<()> {
    let mut base = load_existing(base_dir);
    if !base_dir.exists() {
        println!("{}", dim(&format!("base {} does not exist — creating it.", base_dir.display())));
    } else if base.ids.is_empty() {
        println!("{}", dim(&format!("base {} has no entries — merging as a fresh catalog.", base_dir.display())));
    }

    // Process in a stable order so output and any conflicts are reproducible.
    others.sort_by(|a, b| a.0.cmp(&b.0));

    let (mut new_entries, mut merged_entries, mut added_links) = (0usize, 0usize, 0usize);
    for (key, content) in others {
        let id = key.1;
        let data: ExEntry = toml::from_str(&content)
            .with_context(|| format!("parsing {}-{}", key.0, id))?;
        let onote = data.note.clone();
        let otags = data.tags.clone();
        let omtype = data.media_type.clone().unwrap_or_else(|| key.0.clone());
        let mut incoming: Vec<ReleaseOut> = data.releases.into_iter().map(flatten_release).collect();
        // Consolidate the incoming entry so a brand-new ficha lands tidy; a
        // merged one is folded again inside merge_into.
        if consolidate_enabled() {
            consolidate_releases(&mut incoming);
        }

        if base.ids.contains(&key) {
            // Same entry on both sides: fold the new links into the base entry.
            let base_path = base.paths[&key].clone();
            let bdata: ExEntry = toml::from_str(&fs::read_to_string(&base_path)?)
                .with_context(|| format!("parsing {}", base_path.display()))?;
            let bmtype = bdata.media_type.unwrap_or_else(|| key.0.clone());
            let bnote = bdata.note;
            let btags = bdata.tags;
            let mut releases: Vec<ReleaseOut> = bdata.releases.into_iter().map(flatten_release).collect();
            let n = merge_into(&mut releases, incoming);
            if n > 0 {
                if !dry_run {
                    fs::write(&base_path, render_entry(&bmtype, id, &releases, &bnote, &btags))?;
                }
                merged_entries += 1;
                added_links += n;
                println!("  {} merge  {bmtype}-{id}  {}", cyan("^"), cyan(&format!("+{n} links")));
            }
        } else {
            // Only in the other side: add it to the base under its per-type subdir.
            let links: usize = incoming.iter().map(|r| r.links.len()).sum();
            let dest = base_dir.join(subdir(&omtype)).join(format!("{omtype}-{id}.toml"));
            if !dry_run {
                if let Some(p) = dest.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&dest, render_entry(&omtype, id, &incoming, &onote, &otags))?;
            }
            base.ids.insert(key.clone());
            base.paths.insert(key, dest);
            new_entries += 1;
            added_links += links;
            println!("  {} new    {omtype}-{id}  ({links} links)", green("+"));
        }
    }

    println!(
        "\n{}: {} new entries, {} merged, {} links added{}",
        bold("merge"),
        green(&new_entries.to_string()),
        cyan(&merged_entries.to_string()),
        added_links,
        if dry_run { dim(" (dry run, nothing written)") } else { String::new() }
    );
    Ok(())
}
