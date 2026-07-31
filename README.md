# wdb-generator

A high-throughput PGN-to-SQLite compiler that builds a **weighted opening/path database** ("WDB") from a large PGN file. It walks the mainline moves of every game, records each position (as a truncated FEN) and each move taken from it, and tallies white/draw/black outcomes for that specific path — the result is a queryable tree of "from this position, this move was played N times, with this W/D/B split."

Built for very large PGN collections (millions of games) with resumability, deduplication, and a bounded RAM budget.

## Features

- **Resumable** — progress (`last_completed_game`) is checkpointed to SQLite metadata, so a killed or `Ctrl-C`'d run picks up exactly where it left off.
- **Deduplication** — each game's raw PGN text is SHA-256 hashed and recorded in `processed_games`; re-running over a file (or a file with overlapping games) won't double-count.
- **Bounded-memory LRU caching** — FEN → id and (FEN, SAN) → path-id lookups are cached in-memory (LRU) to avoid a DB round-trip on every ply, tuned to fit inside a ~12 GB budget.
- **Mainline-only** — variations/sidelines in the PGN are skipped (`Skip(true)`); only the played line is recorded.
- **Ply-limited** — only the first `PLY_LIMIT` half-moves of each game are processed (opening/early-middlegame focus).
- **Invalid game quarantine** — games with unparseable or illegal SAN moves are skipped and appended to `invalid_games.pgn` for later inspection.
- **Graceful shutdown** — `Ctrl-C` finishes the current transaction and exits cleanly rather than corrupting the DB.
- **Live progress bar** — game throughput, cache hit rates, cache fill %, DB size, and ETA.

## Requirements

- Rust (2024 edition toolchain)
- A PGN file (`.pgn`) to process

## Build

```bash
cargo build --release
```

## Usage

```bash
./target/release/wdb-generator path/to/games.pgn
```

On first run, the tool does a fast single pass over the file to count total games (for the progress bar), then begins processing. The count is cached in the `metadata` table keyed by file path + size, so subsequent runs against the same file skip the re-scan.

To resume an interrupted run, just re-run the same command — it reads `last_completed_game` from the database and continues from there.

## Output

Everything is written to `wdb-masters.sqlite` (WAL mode) in the working directory, with these tables:

| Table              | Purpose                                                                 |
|--------------------|--------------------------------------------------------------------------|
| `fens`             | Unique positions, stored as short FEN (board, side to move, castling, en passant — no move clocks) |
| `paths`            | Edges between positions: `source` FEN id → `move` FEN id via `san`, with `white`/`draw`/`black` result counters |
| `metadata`         | Key/value store for resume state and cached game-count                 |
| `processed_games`  | SHA-256 hashes of already-ingested games, for deduplication             |

Two side files are also produced:

- `invalid_games.pgn` — raw PGN text of any game that failed SAN parsing or move legality checks (truncated fresh each run)
- `stats.dat` — one line per processed game with its processing time in seconds, appended across runs

## Tuning

Key constants live at the top of `main.rs`:

| Constant           | Default      | Meaning                                      |
|--------------------|--------------|-----------------------------------------------|
| `PLY_LIMIT`        | 53           | Max half-moves processed per game             |
| `COMMIT_INTERVAL`  | 10,000       | Games per SQLite transaction commit           |
| `FEN_CACHE_CAP`    | 40,000,000   | Max entries in the FEN LRU cache              |
| `PATH_CACHE_CAP`   | 60,000,000   | Max entries in the path LRU cache             |

These are sized for a ~12 GB RAM budget (see comments in `main.rs`); adjust down if running on a smaller machine.

## Notes

- Only games with a recognized `Result` tag (`1-0`, `1/2-1/2`, `0-1`) are counted; games with any other or missing result are skipped.
- Player rating (Elo) is **not** currently used as a filter — instead relies on pgn-extract to pre-filter games into the suitable ELO range.