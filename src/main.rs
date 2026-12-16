#![deny(clippy::all)]

use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use lq::utils::Question;
use lq::{app, config, exercise, stats};
use sha2::{Digest, Sha256};

/// CLI definition for the `lq` binary.
#[derive(Parser)]
#[command(name = "lq", version, about = "LangQuest - interactive programming exercises")]
struct Cli {
  /// Path to exercise repository root
  #[arg(short = 'r', long, global = true)]
  repo: Option<PathBuf>,

  /// Wipe all progress in lq.toml and start fresh
  #[arg(long)]
  reset: bool,

  /// Display detailed statistics about exercise progress
  #[arg(short = 's', long)]
  stats: bool,

  /// Print version and hashes of embedded crypto keys, then exit
  #[arg(short = 'k', long)]
  keys: bool,

  /// Print the toolchain report (lq.toml location + tool status), then exit
  #[arg(short = 't', long)]
  toolchain: bool,

  /// Grade student; Read-only progress file
  #[cfg(feature = "grading")]
  #[arg(long)]
  grade: bool,

  #[command(subcommand)]
  command: Option<Command>,
}

/// Subcommands available in `lq`.
#[derive(Subcommand)]
enum Command {
  /// Scaffold a new lq.toml based on the discovered exercise structure
  Init,
  /// Print current exercise and overall progress
  Status,
  /// Check if every exercise in the repo parses correctly
  Verify,
  /// Encrypt every `solution/` file in place (teacher → student repo, for CI)
  SealSolutions,
}

fn main() -> Result<()> {
  let cli = Cli::parse();

  if cli.keys {
    return handle_keys();
  }

  if cli.toolchain {
    return handle_toolchain(cli.repo);
  }

  if cli.reset {
    return handle_reset(cli.repo);
  }

  if cli.stats {
    return handle_stats(cli.repo);
  }

  match cli.command {
    Some(Command::Init) => handle_init(cli.repo),
    Some(Command::Status) => handle_status(cli.repo),
    Some(Command::Verify) => handle_verify(cli.repo),
    Some(Command::SealSolutions) => handle_seal_solutions(cli.repo),
    #[cfg(feature = "grading")]
    None => handle_default(cli.repo, cli.grade),
    #[cfg(not(feature = "grading"))]
    None => handle_default(cli.repo, false),
  }
}

/// Handle `-k` / `--keys`: print the binary version and deterministic hashes
/// of the three embedded crypto keys.
fn handle_keys() -> Result<()> {
  const PROGRESS_KEY: &str = env!("PROGRESS_KEY");
  const ATTEST_KEY: &str = env!("ATTEST_KEY");
  const SOLUTION_KEY: &str = env!("SOLUTION_KEY");

  fn hex_sha256(input: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(input);
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
      use std::fmt::Write as _;
      let _ = write!(&mut out, "{b:02x}");
    }
    out
  }

  println!("lq version: {}", env!("CARGO_PKG_VERSION"));
  println!("progress_key_sha256: {}", hex_sha256(PROGRESS_KEY.as_bytes()));
  println!("attest_key_sha256:   {}", hex_sha256(ATTEST_KEY.as_bytes()));
  println!("solution_key_sha256: {}", hex_sha256(SOLUTION_KEY.as_bytes()));

  Ok(())
}

/// Handle `seal-solutions`: encrypt every file under each `solution/` directory
/// in the repo, in place. There is deliberately no CLI command to reverse this
/// (students must not be able to bulk-decrypt solutions); the teacher's source
/// repo is the plaintext of record.
fn handle_seal_solutions(repo: Option<PathBuf>) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;
  let count = lq::solutions::seal_solutions_in(&repo_path)?;
  println!("Sealed {count} solution file(s) in {}", repo_path.display());
  Ok(())
}

/// Handle the `--reset` flag: wipe all progress after user confirmation.
fn handle_reset(repo: Option<PathBuf>) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;

  println!("[!] This will delete all progress in lq.toml. This cannot be undone.");

  let answer = Question::ask("    Type \"yes, reset progress\" to confirm.")
    .exact_yes("yes, reset progress")
    .prompt()?;

  if !answer {
    println!("Cancelled.");
    return Ok(());
  }

  let cfg_path = config::config_path(&repo_path);
  // Tolerate a corrupt progress file here: reset wipes it anyway, so a student
  // with a damaged file must still be able to recover.
  let mut cfg = config::ProjectConfig::load_lenient(&cfg_path)?;

  // Only the bound owner may reset their progress.
  let owner = lq::identity::authorize(&repo_path, cfg.owner.clone()).map_err(|reason| anyhow::anyhow!("progress locked: {reason}"))?;
  cfg.owner = Some(owner);

  let (_tree, all_exercises, _errors) = exercise::discover_exercises(&repo_path);

  let first_exercise = all_exercises.first().map(|e| e.relative_path.as_str());

  cfg.reset(first_exercise);
  cfg.save(&cfg_path)?;

  Ok(())
}

/// Run exercise discovery over the repo, print the load summary (including
/// every exercise that failed to parse), and return the results.
fn verify_repo(repo_path: &std::path::Path) -> (Vec<exercise::Exercise>, Vec<(PathBuf, lq::error::ExerciseError)>) {
  let (_tree, all_exercises, errors) = exercise::discover_exercises(repo_path);
  println!("Exercises loaded: {}", all_exercises.len());
  if !errors.is_empty() {
    println!("Failed exercises: {}", errors.len());
    for (path, err) in &errors {
      println!("  {}:", path.display());
      println!("    {err}");
    }
  }
  (all_exercises, errors)
}

/// Handle the `verify` subcommand: report whether every exercise in the repo
/// parses correctly. Exits with a non-zero status if any exercise failed.
fn handle_verify(repo: Option<PathBuf>) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;
  let (_all_exercises, errors) = verify_repo(&repo_path);

  if !errors.is_empty() {
    std::process::exit(1);
  };

  println!("All exercises parse correctly.");
  Ok(())
}

/// Handle the `init` subcommand: verify the repo's exercise structure and
/// scaffold a fresh `lq.toml` from it. Does not overwrite an existing lq.toml.
fn handle_init(repo: Option<PathBuf>) -> Result<()> {
  // `resolve_repo_path` searches for an existing lq.toml, which `init` is
  // meant to create: without `--repo`, scaffold in the current directory.
  let repo_path = match repo {
    Some(path) => config::resolve_repo_path(Some(&path))?,
    None => std::env::current_dir()?,
  };
  let cfg_path = config::config_path(&repo_path);
  if cfg_path.exists() {
    anyhow::bail!("{} already exists", cfg_path.display());
  }
  if config::progress_path(&cfg_path).exists() {
    anyhow::bail!("progress file {} already exists", config::progress_path(&cfg_path).display());
  }

  let (all_exercises, errors) = verify_repo(&repo_path);
  if !errors.is_empty() {
    anyhow::bail!("refusing to scaffold: exercises failed to parse");
  }
  if all_exercises.is_empty() {
    anyhow::bail!("no exercises found in {}.", repo_path.display());
  }

  let mut cfg = config::ProjectConfig {
    current_exercise: all_exercises.first().map(|e| e.relative_path.clone()),
    ..Default::default()
  };
  for exercise in &all_exercises {
    cfg.exercises.entry(exercise.relative_path.clone()).or_default();
  }
  cfg.save(&cfg_path)?;

  println!("Scaffolded {}.", cfg_path.display());
  Ok(())
}

/// Handle the `status` subcommand.
///
/// `status` and `-s`/`--stats` show the same complete report; `status` is a
/// convenient alias.
fn handle_status(repo: Option<PathBuf>) -> Result<()> {
  handle_stats(repo)
}

/// Handle the `stats` subcommand / `-s` flag: print the complete status report
/// and write the machine-readable `results.toml`.
fn handle_stats(repo: Option<PathBuf>) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;
  stats::run(&repo_path)
}

/// Build the toolchain report: the `lq.toml` location plus the resolution
/// status of every tool configured in it. Shared by `--toolchain` and startup.
fn toolchain_report_lines(repo_path: &std::path::Path) -> Vec<String> {
  let cfg_path = config::config_path(repo_path);
  let cfg = config::ProjectConfig::load_lenient(&cfg_path).unwrap_or_default();

  let mut lines = vec![if cfg_path.exists() {
    format!("Config: {} (found)", cfg_path.display())
  } else {
    format!("Config: {} (not found - using built-in defaults)", cfg_path.display())
  }];
  lines.push("Tools (from lq.toml):".to_string());
  for tool in lq::runner::diagnose(&cfg) {
    let mark = if tool.found { "✓" } else { "✗" };
    lines.push(format!("  {mark} {:<9} {}", tool.label, tool.detail));
  }
  lines
}

/// Handle `-t` / `--toolchain`: print the toolchain report to stdout and exit,
/// without launching the TUI.
fn handle_toolchain(repo: Option<PathBuf>) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;
  for line in toolchain_report_lines(&repo_path) {
    println!("{line}");
  }
  Ok(())
}

/// Default handler (no subcommand, no `--reset`): launch the TUI.
///
/// In grade mode the TUI runs normally, but the progress file is ro
fn handle_default(repo: Option<PathBuf>, grade_mode: bool) -> Result<()> {
  let repo_path = config::resolve_repo_path(repo.as_deref())?;
  eprintln!("   Repository: {}", repo_path.display());
  if grade_mode {
    eprintln!("   Grade mode: progress is read-only.");
  }

  if lq::update::check_and_prompt() {
    return Ok(());
  }

  // Print the config location and tool-resolution report FIRST, before the
  // heavier work (identity binding + exercise discovery), so it stays on screen
  // long enough to read.
  for line in toolchain_report_lines(&repo_path) {
    eprintln!("   {line}");
  }

  eprint!("   Loading exercises…");
  std::io::stderr().flush()?;
  let mut application = app::App::new(repo_path, grade_mode)?;

  let total = application.exercises.len();
  eprintln!(" found {total} exercise(s) across {} module(s).", application.tree.len());
  eprintln!("   Entering TUI (press q to quit)…");

  application.run()?;

  eprintln!("   Goodbye!");
  Ok(())
}
