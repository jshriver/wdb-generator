use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use lru::LruCache;
use pgn_reader::{Reader, RawTag, SanPlus, Skip, Visitor};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use shakmaty::{Chess, EnPassantMode, Move, Position, fen::Fen, san::San};

// ── Tuning constants ──────────────────────────────────────────────────────────

const COMMIT_INTERVAL: usize = 10_000;
const PLY_LIMIT:       usize = 53;
const INVALID_PGN_PATH: &str = "invalid_games.pgn";
const STATS_PATH:       &str = "stats.dat";

// 12 GB RAM budget:
//   FEN cache:  40 M × ~90 bytes  ≈ 3.6 GB  (committed)
//   Path cache: 60 M × ~70 bytes  ≈ 4.2 GB  (committed)
//   SQLite page cache: 2 GB
//   OS + binary:       ~0.2 GB
//   Total:             ~10 GB  (2 GB headroom)
const FEN_CACHE_CAP:  usize = 40_000_000;
const PATH_CACHE_CAP: usize = 60_000_000;

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(name = "wdb-generator")]
struct Args {
    pgn_path: String,
}

// ── FEN helper ────────────────────────────────────────────────────────────────

/// Board · side · castling · en-passant  (drops halfmove + fullmove clocks).
#[inline]
fn short_fen(pos: &Chess) -> String {
    let full = Fen::from_position(pos, EnPassantMode::Legal).to_string();
    let mut parts = full.splitn(6, ' ');
    let board    = parts.next().unwrap_or("");
    let side     = parts.next().unwrap_or("");
    let castling = parts.next().unwrap_or("");
    let ep       = parts.next().unwrap_or("");
    format!("{board} {side} {castling} {ep}")
}

// ── LRU caches ────────────────────────────────────────────────────────────────

struct Caches {
    fens:  LruCache<String, i64>,
    paths: LruCache<(i64, String), i64>,
}

impl Caches {
    fn new() -> Self {
        Self {
            fens:  LruCache::new(NonZeroUsize::new(FEN_CACHE_CAP).unwrap()),
            paths: LruCache::new(NonZeroUsize::new(PATH_CACHE_CAP).unwrap()),
        }
    }

    fn fen_fill_pct(&self) -> f64 {
        100.0 * self.fens.len() as f64 / FEN_CACHE_CAP as f64
    }

    fn path_fill_pct(&self) -> f64 {
        100.0 * self.paths.len() as f64 / PATH_CACHE_CAP as f64
    }
}

// ── Database setup ────────────────────────────────────────────────────────────

fn setup_db(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    conn.execute_batch("PRAGMA cache_size = -2097152;")?;
    conn.execute_batch("PRAGMA temp_store = MEMORY;")?;
    conn.execute_batch("PRAGMA wal_autocheckpoint = 10000;")?;
    conn.execute_batch("PRAGMA mmap_size = 4294967296;")?;
    conn.execute_batch("PRAGMA page_size = 8192;")?;

    conn.execute_batch("
        CREATE TABLE IF NOT EXISTS fens (
            id  INTEGER PRIMARY KEY AUTOINCREMENT,
            fen TEXT UNIQUE NOT NULL
        );
        CREATE TABLE IF NOT EXISTS paths (
            id     INTEGER PRIMARY KEY AUTOINCREMENT,
            source INTEGER NOT NULL,
            move   INTEGER NOT NULL,
            san    TEXT    NOT NULL,
            white  INTEGER NOT NULL DEFAULT 0,
            draw   INTEGER NOT NULL DEFAULT 0,
            black  INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS metadata (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS processed_games (
            hash TEXT PRIMARY KEY
        );
        CREATE INDEX IF NOT EXISTS idx_fens_fen         ON fens(fen);
        CREATE INDEX IF NOT EXISTS idx_paths_source_san ON paths(source, san);
    ")?;
    Ok(())
}

fn get_metadata(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT value FROM metadata WHERE key = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

fn set_metadata(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)")?
        .execute(rusqlite::params![key, value])?;
    Ok(())
}

// ── Hot-path DB helpers (prepared/cached statements, no per-lookup I/O) ───────

fn get_or_insert_fen(
    conn:    &Connection,
    cache:   &mut Caches,
    fen:     &str,
    hits:    &mut u64,
    lookups: &mut u64,
) -> Result<i64> {
    *lookups += 1;
    if let Some(&id) = cache.fens.get(fen) {
        *hits += 1;
        return Ok(id);
    }

    let id: Option<i64> = conn
        .prepare_cached("SELECT id FROM fens WHERE fen = ?1")?
        .query_row([fen], |r| r.get(0))
        .optional()?;

    if let Some(id) = id {
        cache.fens.put(fen.to_owned(), id);
        return Ok(id);
    }

    conn.prepare_cached("INSERT INTO fens (fen) VALUES (?1)")?
        .execute([fen])?;
    let id = conn.last_insert_rowid();
    cache.fens.put(fen.to_owned(), id);
    Ok(id)
}

fn update_path(
    conn:         &Connection,
    cache:        &mut Caches,
    board_id:     i64,
    move_id:      i64,
    san:          &str,
    result:       GameResult,
    path_hits:    &mut u64,
    path_lookups: &mut u64,
) -> Result<()> {
    *path_lookups += 1;
    let key = (board_id, san.to_owned());

    // Fixed, literal SQL per result so each variant gets its own cached statement.
    let update_sql = match result {
        GameResult::White => "UPDATE paths SET white = white + 1 WHERE id = ?1",
        GameResult::Draw  => "UPDATE paths SET draw  = draw  + 1 WHERE id = ?1",
        GameResult::Black => "UPDATE paths SET black = black + 1 WHERE id = ?1",
    };

    if let Some(&path_id) = cache.paths.get(&key) {
        *path_hits += 1;
        conn.prepare_cached(update_sql)?.execute([path_id])?;
        return Ok(());
    }

    let existing: Option<i64> = conn
        .prepare_cached("SELECT id FROM paths WHERE source = ?1 AND san = ?2")?
        .query_row(rusqlite::params![board_id, san], |r| r.get(0))
        .optional()?;

    if let Some(path_id) = existing {
        cache.paths.put(key, path_id);
        conn.prepare_cached(update_sql)?.execute([path_id])?;
    } else {
        let (w, d, b) = result.counts();
        conn.prepare_cached(
            "INSERT INTO paths (source, move, san, white, draw, black) VALUES (?1,?2,?3,?4,?5,?6)",
        )?
        .execute(rusqlite::params![board_id, move_id, san, w, d, b])?;
        let path_id = conn.last_insert_rowid();
        cache.paths.put(key, path_id);
    }
    Ok(())
}

// ── Game result ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum GameResult { White, Draw, Black }

impl GameResult {
    fn from_bytes(b: &[u8]) -> Option<Self> {
        match b {
            b"1-0"     => Some(Self::White),
            b"1/2-1/2" => Some(Self::Draw),
            b"0-1"     => Some(Self::Black),
            _          => None,
        }
    }
    fn counts(self) -> (i64, i64, i64) {
        match self {
            Self::White => (1, 0, 0),
            Self::Draw  => (0, 1, 0),
            Self::Black => (0, 0, 1),
        }
    }
}

// ── PGN Visitor ───────────────────────────────────────────────────────────────

struct GameTags {
    result:   Option<GameResult>,
    pgn_text: String,
}

struct GameMovetext {
    result:   Option<GameResult>,
    sans:     Vec<String>,
    pgn_text: String,
}

struct GameData {
    result:   Option<GameResult>,
    sans:     Vec<String>,
    pgn_text: String,
}

struct GameVisitor;

impl Visitor for GameVisitor {
    type Tags     = GameTags;
    type Movetext = GameMovetext;
    type Output   = GameData;

    fn begin_tags(&mut self) -> ControlFlow<Self::Output, Self::Tags> {
        ControlFlow::Continue(GameTags {
            result:   None,
            pgn_text: String::new(),
        })
    }

    fn tag(
        &mut self,
        tags:  &mut Self::Tags,
        name:  &[u8],
        value: RawTag<'_>,
    ) -> ControlFlow<Self::Output> {
        tags.pgn_text.push('[');
        tags.pgn_text.push_str(&String::from_utf8_lossy(name));
        tags.pgn_text.push_str(" \"");
        tags.pgn_text.push_str(&String::from_utf8_lossy(value.as_bytes()));
        tags.pgn_text.push_str("\"]\n");

        if name == b"Result" {
            tags.result = GameResult::from_bytes(value.as_bytes());
        }
        ControlFlow::Continue(())
    }

    fn begin_movetext(
        &mut self,
        tags: Self::Tags,
    ) -> ControlFlow<Self::Output, Self::Movetext> {
        ControlFlow::Continue(GameMovetext {
            result:   tags.result,
            sans:     Vec::new(),
            pgn_text: tags.pgn_text,
        })
    }

    fn san(
        &mut self,
        movetext: &mut Self::Movetext,
        san_plus: SanPlus,
    ) -> ControlFlow<Self::Output> {
        let s = san_plus.to_string();
        movetext.pgn_text.push_str(&s);
        movetext.pgn_text.push(' ');
        movetext.sans.push(s);
        ControlFlow::Continue(())
    }

    fn begin_variation(
        &mut self,
        _movetext: &mut Self::Movetext,
    ) -> ControlFlow<Self::Output, Skip> {
        ControlFlow::Continue(Skip(true)) // mainline only
    }

    fn end_game(&mut self, movetext: Self::Movetext) -> Self::Output {
        GameData {
            result:   movetext.result,
            sans:     movetext.sans,
            pgn_text: movetext.pgn_text,
        }
    }
}

// ── Utilities ─────────────────────────────────────────────────────────────────

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn append_invalid(pgn_text: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(INVALID_PGN_PATH) {
        let _ = writeln!(f, "{}\n", pgn_text);
    }
}

/// Cheap single-pass scan counting `[Event "` occurrences, used only to size the
/// progress bar. Handles matches split across read-buffer boundaries.
fn count_games(path: &str) -> Result<u64> {
    let pattern = b"[Event \"";
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut carry: Vec<u8> = Vec::new();
    let mut count = 0u64;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }

        let mut hay = std::mem::take(&mut carry);
        hay.extend_from_slice(&buf[..n]);

        let mut i = 0;
        while i + pattern.len() <= hay.len() {
            if &hay[i..i + pattern.len()] == pattern {
                count += 1;
                i += pattern.len();
            } else {
                i += 1;
            }
        }

        let keep = pattern.len().saturating_sub(1);
        let start = hay.len().saturating_sub(keep);
        carry = hay[start..].to_vec();
    }

    Ok(count)
}

/// Reuses a cached total-game count from a previous run against the same file
/// (matched by path + size) so resumed runs skip the re-scan.
fn total_games_for(conn: &Connection, pgn_path: &str) -> Result<u64> {
    let file_size = std::fs::metadata(pgn_path)?.len();

    let cached_path = get_metadata(conn, "pgn_path")?;
    let cached_size = get_metadata(conn, "pgn_size")?;
    let cached_total = get_metadata(conn, "total_games")?;

    if let (Some(p), Some(s), Some(t)) = (cached_path, cached_size, cached_total) {
        if p == pgn_path && s == file_size.to_string() {
            if let Ok(total) = t.parse::<u64>() {
                return Ok(total);
            }
        }
    }

    let total = count_games(pgn_path)?;
    set_metadata(conn, "pgn_path", pgn_path)?;
    set_metadata(conn, "pgn_size", &file_size.to_string())?;
    set_metadata(conn, "total_games", &total.to_string())?;
    Ok(total)
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn main() -> Result<()> {
    let args = Args::parse();

    let conn = Connection::open("wdb-masters.sqlite").context("Cannot open wdb-masters.sqlite")?;
    setup_db(&conn)?;

    let start_from_game: usize = get_metadata(&conn, "last_completed_game")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    println!("Resuming from game #{}", start_from_game + 1);
    println!(
        "Caches: {} M FEN (~{} GB)  +  {} M paths (~{} GB)  |  SQLite: 2 GB page cache, 4 GB mmap",
        FEN_CACHE_CAP  / 1_000_000, FEN_CACHE_CAP  * 90 / 1_000_000_000,
        PATH_CACHE_CAP / 1_000_000, PATH_CACHE_CAP * 70 / 1_000_000_000,
    );
    println!("Counting games in {}…", args.pgn_path);
    let total_games = total_games_for(&conn, &args.pgn_path)?;
    println!("Found {total_games} games total.");

    File::create(INVALID_PGN_PATH)?;
    let stats_file = OpenOptions::new().create(true).append(true).open(STATS_PATH)?;
    let mut stats_writer = BufWriter::new(stats_file);

    let pgn_file = File::open(&args.pgn_path)
        .with_context(|| format!("Cannot open {}", args.pgn_path))?;
    let mut reader  = Reader::new(pgn_file);
    let mut visitor = GameVisitor;
    let mut cache   = Caches::new();

    // ── Graceful shutdown flag ────────────────────────────────────────────────
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let shutdown = shutdown.clone();
        ctrlc::set_handler(move || {
            shutdown.store(true, Ordering::SeqCst);
        })?;
    }

    // ── Progress bar ──────────────────────────────────────────────────────────
    let remaining = total_games.saturating_sub(start_from_game as u64);
    let pb = ProgressBar::new(remaining);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{bar:38.cyan/blue}] {pos}/{len} games ({percent}%) | {per_sec} | ETA {eta} | {msg}",
        )?
        .progress_chars("=>-"),
    );

    let mut game_index:    usize = 0;
    let mut game_count:    usize = 0;
    let mut skipped:       usize = 0;
    let mut fen_hits:      u64   = 0;
    let mut fen_lookups:   u64   = 0;
    let mut path_hits:     u64   = 0;
    let mut path_lookups:  u64   = 0;
    let mut time_sum:      f64   = 0.0;
    let mut time_count:    u64   = 0;
    let mut window: VecDeque<f64> = VecDeque::with_capacity(COMMIT_INTERVAL);
    let mut db_size_mb:    u64   = 0;
    let start_time = Instant::now();

    conn.execute_batch("BEGIN")?;

    while let Some(game) = reader.read_game(&mut visitor)? {
        if shutdown.load(Ordering::SeqCst) {
            pb.println("\n🛑 Shutdown requested — committing and exiting cleanly…");
            break;
        }

        // ── Periodic commit ──────────────────────────────────────────────────
        if game_count > 0 && game_count % COMMIT_INTERVAL == 0 {
            conn.execute_batch("COMMIT")?;
            stats_writer.flush()?;

            let elapsed = start_time.elapsed().as_secs();
            let avg = if window.is_empty() { 0.0 } else { window.iter().sum::<f64>() / window.len() as f64 };
            let fen_pct  = if fen_lookups  > 0 { 100 * fen_hits  / fen_lookups  } else { 0 };
            let path_pct = if path_lookups > 0 { 100 * path_hits / path_lookups } else { 0 };
            db_size_mb = std::fs::metadata("wdb-masters.sqlite").map(|m| m.len() / 1_000_000).unwrap_or(0);

            pb.println(format!(
                "💾 Committed {COMMIT_INTERVAL} games | Avg: {avg:.4}s | Runtime: {}s | \
                 FEN {fen_pct}% | Path {path_pct}% | DB {db_size_mb} MB",
                elapsed,
            ));
            conn.execute_batch("BEGIN")?;
        }

        game_index += 1;
        if game_index <= start_from_game { continue; }

        let abs_no = start_from_game + game_count + 1;

        // ── Validate result ──────────────────────────────────────────────────
        let result = match game.result {
            Some(r) => r,
            None => {
                skipped += 1;
                pb.println(format!("⚠️  Game #{abs_no}: no valid result – skipping"));
                continue;
            }
        };

        // ── Duplicate check ──────────────────────────────────────────────────
        let game_hash = sha256_hex(game.pgn_text.as_bytes());
        let already: Option<i64> = conn
            .prepare_cached("SELECT 1 FROM processed_games WHERE hash = ?1")?
            .query_row([&game_hash], |r| r.get(0))
            .optional()?;
        if already.is_some() {
            skipped += 1;
            pb.set_position((game_count + skipped) as u64);
            continue;
        }

        // ── Replay & validate moves ──────────────────────────────────────────
        let game_start = Instant::now();

        let mut pos: Chess = Chess::default();
        let mut resolved: Vec<(String, Move)> = Vec::new();
        let mut bad = false;

        for san_str in game.sans.iter().take(PLY_LIMIT) {
            let san = match san_str.parse::<San>() {
                Ok(s)  => s,
                Err(e) => {
                    pb.println(format!("⚠️  Game #{abs_no}: SAN parse {san_str:?} — {e}"));
                    append_invalid(&game.pgn_text);
                    bad = true;
                    break;
                }
            };
            let m = match san.to_move(&pos) {
                Ok(m)  => m,
                Err(e) => {
                    pb.println(format!("⚠️  Game #{abs_no}: illegal {san_str:?} — {e}"));
                    append_invalid(&game.pgn_text);
                    bad = true;
                    break;
                }
            };
            resolved.push((san_str.clone(), m));
            let m_copy = resolved.last().unwrap().1.clone();
            pos.play_unchecked(m_copy);
        }
        if bad {
            skipped += 1;
            pb.set_position((game_count + skipped) as u64);
            continue;
        }

        // ── Write to DB ──────────────────────────────────────────────────────
        let mut pos: Chess = Chess::default();
        let mut db_err = false;

        for (san_str, m) in &resolved {
            let board_fen = short_fen(&pos);
            let board_id = match get_or_insert_fen(
                &conn, &mut cache, &board_fen, &mut fen_hits, &mut fen_lookups,
            ) {
                Ok(id) => id,
                Err(e) => { pb.println(format!("DB error: {e}")); db_err = true; break; }
            };

            let mut next = pos.clone();
            next.play_unchecked(m.clone());
            let move_fen = short_fen(&next);
            let move_id = match get_or_insert_fen(
                &conn, &mut cache, &move_fen, &mut fen_hits, &mut fen_lookups,
            ) {
                Ok(id) => id,
                Err(e) => { pb.println(format!("DB error: {e}")); db_err = true; break; }
            };

            if let Err(e) = update_path(
                &conn, &mut cache, board_id, move_id, san_str, result,
                &mut path_hits, &mut path_lookups,
            ) {
                pb.println(format!("DB error: {e}"));
                db_err = true;
                break;
            }

            pos.play_unchecked(m.clone());
        }
        if db_err {
            skipped += 1;
            pb.set_position((game_count + skipped) as u64);
            continue;
        }

        let elapsed = game_start.elapsed().as_secs_f64();
        writeln!(stats_writer, "{elapsed:.4}")?;
        time_sum += elapsed;
        time_count += 1;
        if window.len() == COMMIT_INTERVAL { window.pop_front(); }
        window.push_back(elapsed);
        game_count += 1;

        conn.prepare_cached("INSERT OR IGNORE INTO processed_games (hash) VALUES (?1)")?
            .execute([&game_hash])?;
        set_metadata(&conn, "last_completed_game", &(start_from_game + game_count).to_string())?;

        // ── Live status line ──────────────────────────────────────────────────
        let fen_pct  = if fen_lookups  > 0 { 100 * fen_hits  / fen_lookups  } else { 0 };
        let path_pct = if path_lookups > 0 { 100 * path_hits / path_lookups } else { 0 };
        pb.set_position((game_count + skipped) as u64);
        pb.set_message(format!(
            "fen {fen_pct}% ({:.0}%full) | path {path_pct}% ({:.0}%full) | skipped {skipped} | db {db_size_mb} MB",
            cache.fen_fill_pct(), cache.path_fill_pct(),
        ));
    }

    // ── Final commit + checkpoint ─────────────────────────────────────────────
    if let Err(e) = conn.execute_batch("COMMIT") {
        pb.println(format!("❌ Final commit failed: {e}"));
        conn.execute_batch("ROLLBACK")?;
    }
    stats_writer.flush()?;

    pb.finish_and_clear();
    println!("🔄 WAL checkpoint…");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;

    // ── Summary ───────────────────────────────────────────────────────────────
    let total   = start_time.elapsed().as_secs();
    let fen_pct  = if fen_lookups  > 0 { 100 * fen_hits  / fen_lookups  } else { 0 };
    let path_pct = if path_lookups > 0 { 100 * path_hits / path_lookups } else { 0 };
    println!("\n📊 Summary");
    println!("   Processed : {game_count}");
    println!("   Skipped   : {skipped}");
    println!("   Runtime   : {:02}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60);
    if time_count > 0 {
        println!("   Avg/game  : {:.4}s", time_sum / time_count as f64);
    }
    println!("   FEN cache : {fen_pct}% ({fen_hits}/{fen_lookups})");
    println!("   Path cache: {path_pct}% ({path_hits}/{path_lookups})");

    if shutdown.load(Ordering::SeqCst) {
        println!("⏸️  Stopped early by user request — resume any time, progress is saved.");
    } else {
        println!("✅ Done.");
    }
    Ok(())
}