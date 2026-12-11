//! `sm run claude|codex|agy` (sm#2799, sm#2806): run a headless
//! `claude -p`, `codex exec` or `agy -p` with no tmux seat, and report its
//! usage to sm so the quota meters and the usage ledger see it.
//!
//! Each run streams JSON events from the tool; `sm run` reads them, prints
//! what the caller asked for, sends Claude's rate-limit readings to sm as
//! they arrive, and on exit sends the run's conversation id, which sm uses
//! to book the transcript (Claude, agy) or rollout (Codex) and, for Codex,
//! to read the rate limits the rollout carries. agy runs also tell sm they
//! are running, so sm keeps polling `agy usage` with no agy seat active, and
//! sm polls it once more when the run ends.

use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Command as Process, Stdio};

/// Run a headless claude, codex or agy and record its quota use with sm.
///
/// Output matches the plain tool: text by default, or what
/// `--output-format` (claude, agy) or `--json` (codex) asks for. The exit code is
/// the tool's. Reporting to sm is best effort: a failure prints a warning to
/// stderr and never fails the run. The run never counts as the calling
/// agent's seat: it is booked to the active account's `unassigned` seat.
#[derive(Args)]
pub(crate) struct RunArgs {
    #[command(subcommand)]
    tool: RunTool,
}

#[derive(Subcommand)]
enum RunTool {
    /// `claude -p ARGS...`; -p is added when missing
    Claude(RunToolArgs),
    /// `codex exec ARGS...` (codex-fork when on PATH); a leading `exec` is optional
    Codex(RunToolArgs),
    /// `agy -p ARGS...`; -p is added when missing. Claude models on agy
    /// (for example `--model claude-opus-5-5-high`) bill agy's 3P bucket
    Agy(RunToolArgs),
}

#[derive(Args)]
struct RunToolArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    Text,
    Json,
    Stream,
}

pub(crate) fn run_headless(client: &ApiClient, args: RunArgs) -> Result<()> {
    let code = match args.tool {
        RunTool::Claude(args) => run_claude(client, args.args)?,
        RunTool::Codex(args) => run_codex(client, args.args)?,
        RunTool::Agy(args) => run_agy(client, args.args)?,
    };
    std::process::exit(code);
}

/// The claude argv `sm run` executes, and the output the caller asked for.
fn claude_argv(args: Vec<String>) -> Result<(Vec<String>, Output)> {
    let (mut argv, output, print, verbose) = print_argv(args)?;
    if !print {
        argv.insert(0, "-p".to_owned());
    }
    if !verbose {
        argv.push("--verbose".to_owned());
    }
    Ok((argv, output))
}

/// The agy argv `sm run` executes, and the output the caller asked for.
/// agy's `-p` takes the prompt as its value, so when it is missing it goes
/// directly before the prompt, the last argument.
fn agy_argv(args: Vec<String>) -> Result<(Vec<String>, Output)> {
    let (mut argv, output, print, _) = print_argv(args)?;
    if !print {
        // The prompt sits before the `--output-format stream-json` appended.
        let Some(prompt) = argv
            .len()
            .checked_sub(3)
            .filter(|&index| !argv[index].starts_with('-'))
        else {
            bail!("give the prompt as the last argument, or with -p PROMPT");
        };
        argv.insert(prompt, "-p".to_owned());
    }
    Ok((argv, output))
}

/// The argv with `--output-format stream-json` appended, the output the
/// caller asked for, and whether print mode (`-p`, `--print`, or agy's
/// `--prompt`) and `--verbose` were given.
fn print_argv(args: Vec<String>) -> Result<(Vec<String>, Output, bool, bool)> {
    let mut output = Output::Text;
    let mut argv = Vec::with_capacity(args.len() + 4);
    let mut print = false;
    let mut verbose = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let format = if arg == "--output-format" {
            Some(
                iter.next()
                    .context("--output-format needs a value: text, json or stream-json")?,
            )
        } else {
            arg.strip_prefix("--output-format=").map(str::to_owned)
        };
        if let Some(format) = format {
            output = match format.as_str() {
                "text" => Output::Text,
                "json" => Output::Json,
                "stream-json" => Output::Stream,
                other => bail!("unknown --output-format {other:?}; use text, json or stream-json"),
            };
            continue;
        }
        print |= ["-p", "--print", "--prompt"]
            .iter()
            .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")));
        verbose |= arg == "--verbose";
        argv.push(arg);
    }
    argv.extend(["--output-format".to_owned(), "stream-json".to_owned()]);
    Ok((argv, output, print, verbose))
}

/// The codex argv `sm run` executes, and the output the caller asked for.
fn codex_argv(mut args: Vec<String>) -> (Vec<String>, Output) {
    if args.first().is_some_and(|arg| arg == "exec") {
        args.remove(0);
    }
    let json = args
        .iter()
        .any(|arg| arg == "--json" || arg == "--experimental-json");
    let mut argv = vec!["exec".to_owned()];
    if !json {
        argv.push("--json".to_owned());
    }
    argv.extend(args);
    (argv, if json { Output::Stream } else { Output::Text })
}

/// Variables that make a child count as the calling sm seat. Inside an agent
/// seat, a headless `claude -p` that kept them would send its hooks as that
/// seat, and sm would repoint the seat's transcript at the headless run and
/// mark the seat idle mid-turn. Without them the run is booked to the
/// `unassigned` seat on the active account.
const SEAT_ENV: [&str; 2] = ["CLAUDE_SESSION_MANAGER_ID", "SM_SESSION_CREDENTIAL"];

/// Prefixes of further variables an agy child drops: `SESSION_MANAGER*`
/// names the calling sm seat, and `ANTIGRAVITY_*` the calling agy
/// conversation when an agy seat runs `sm run agy`.
const AGY_SEAT_ENV_PREFIXES: [&str; 2] = ["SESSION_MANAGER", "ANTIGRAVITY_"];

/// `SM_RUN_<TOOL>_BIN` when set; for codex, `codex-fork` when it is on
/// PATH (sm prefers it for Codex seats, and stock codex refuses some models);
/// else the tool's own name.
fn tool_binary(tool: &str) -> String {
    if let Some(binary) = env::var(format!("SM_RUN_{}_BIN", tool.to_ascii_uppercase()))
        .ok()
        .filter(|value| !value.is_empty())
    {
        return binary;
    }
    let path = env::var_os("PATH").unwrap_or_default();
    if tool == "codex" && on_path("codex-fork", &path) {
        return "codex-fork".to_owned();
    }
    tool.to_owned()
}

fn on_path(binary: &str, path: &std::ffi::OsStr) -> bool {
    env::split_paths(path).any(|dir| dir.join(binary).is_file())
}

fn tool_process(tool: &str, binary: &str, argv: &[String]) -> Process {
    let mut process = Process::new(binary);
    process.args(argv);
    for key in SEAT_ENV {
        process.env_remove(key);
    }
    if tool == "agy" {
        for (key, _) in env::vars_os() {
            if key.to_str().is_some_and(|key| {
                AGY_SEAT_ENV_PREFIXES
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
            }) {
                process.env_remove(key);
            }
        }
    }
    process
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    process
}

/// Spawns the tool with stdout piped and calls `on_line` per stdout line;
/// returns the tool's exit code.
fn stream_tool(
    tool: &str,
    argv: &[String],
    mut on_line: impl FnMut(&str) -> Result<()>,
) -> Result<i32> {
    let binary = tool_binary(tool);
    let mut child = tool_process(tool, &binary, argv)
        .spawn()
        .with_context(|| format!("failed to start {binary}"))?;
    let stdout = child.stdout.take().context("no stdout from the tool")?;
    for line in BufReader::new(stdout).lines() {
        on_line(&line?)?;
    }
    let status = child.wait()?;
    Ok(status.code().unwrap_or(1))
}

/// Bounds each usage report: a stalled sm server must not stall the run
/// whose stdout `sm run` drains, or hold back its exit code.
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);

fn report(client: &ApiClient, body: Value) {
    let client = client.with_timeout(REPORT_TIMEOUT);
    if let Err(error) = client.post_json("/usage/headless-runs", body) {
        eprintln!("sm run: could not record usage with sm: {error:#}");
    }
}

fn working_dir() -> String {
    env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn run_claude(client: &ApiClient, args: Vec<String>) -> Result<i32> {
    let (argv, output) = claude_argv(args)?;
    let mut session_id = None;
    let mut result_line = None;
    let mut stdout = io::stdout().lock();
    let code = stream_tool("claude", &argv, |line| {
        let event = serde_json::from_str::<Value>(line).ok();
        if output == Output::Stream || event.is_none() {
            writeln!(stdout, "{line}")?;
            stdout.flush()?;
        }
        let Some(event) = event else {
            return Ok(());
        };
        if let Some(id) = event["session_id"].as_str() {
            session_id = Some(id.to_owned());
        }
        match event["type"].as_str() {
            Some("rate_limit_event") if event["rate_limit_info"].is_object() => report(
                client,
                json!({"provider": "claude", "rate_limit_info": event["rate_limit_info"]}),
            ),
            Some("result") => result_line = Some((line.to_owned(), event)),
            _ => {}
        }
        Ok(())
    })?;
    if let Some((line, event)) = &result_line {
        match output {
            Output::Text => {
                if let Some(text) = event["result"].as_str() {
                    writeln!(stdout, "{text}")?;
                }
            }
            Output::Json => writeln!(stdout, "{line}")?,
            Output::Stream => {}
        }
        stdout.flush()?;
    }
    if let Some(id) = session_id {
        report(
            client,
            json!({"provider": "claude", "provider_session_id": id, "cwd": working_dir()}),
        );
    }
    Ok(code)
}

/// How often a running agy run tells sm it is still running: on a timer, so
/// a long silent tool call still keeps the `agy usage` poll alive.
const AGY_HEARTBEAT: Duration = Duration::from_secs(300);

/// Reports agy activity now and every [`AGY_HEARTBEAT`] until the returned
/// sender is dropped.
fn agy_heartbeat(client: &ApiClient) -> std::sync::mpsc::Sender<()> {
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let client = client.clone();
    std::thread::spawn(move || loop {
        report(&client, json!({"provider": "agy"}));
        if !matches!(
            stopped.recv_timeout(AGY_HEARTBEAT),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
    });
    stop
}

fn run_agy(client: &ApiClient, args: Vec<String>) -> Result<i32> {
    let (argv, output) = agy_argv(args)?;
    let mut conversation_id = None;
    let mut result = None;
    let heartbeat = agy_heartbeat(client);
    let mut stdout = io::stdout().lock();
    let code = stream_tool("agy", &argv, |line| {
        let event = serde_json::from_str::<Value>(line).ok();
        if output == Output::Stream || event.is_none() {
            writeln!(stdout, "{line}")?;
            stdout.flush()?;
        }
        let Some(event) = event else {
            return Ok(());
        };
        if conversation_id.is_none() {
            conversation_id = event["conversation_id"].as_str().map(str::to_owned);
        }
        if event["event"] == "result" {
            result = Some(event["result"].clone());
        }
        Ok(())
    })?;
    drop(heartbeat);
    if let Some(result) = &result {
        match output {
            Output::Text => {
                if let Some(text) = result["response"].as_str() {
                    writeln!(stdout, "{}", text.trim_end_matches('\n'))?;
                }
                if result["status"]
                    .as_str()
                    .is_some_and(|status| status != "SUCCESS")
                {
                    eprintln!("agy finished with status {}", result["status"]);
                }
            }
            Output::Json => writeln!(stdout, "{result}")?,
            Output::Stream => {}
        }
        stdout.flush()?;
    }
    if let Some(id) = conversation_id {
        report(
            client,
            json!({"provider": "agy", "provider_session_id": id, "cwd": working_dir()}),
        );
    }
    Ok(code)
}

fn run_codex(client: &ApiClient, args: Vec<String>) -> Result<i32> {
    let (argv, output) = codex_argv(args);
    let mut thread_id = None;
    let mut last_message = None;
    let mut stdout = io::stdout().lock();
    let code = stream_tool("codex", &argv, |line| {
        let event = serde_json::from_str::<Value>(line).ok();
        if output == Output::Stream || event.is_none() {
            writeln!(stdout, "{line}")?;
            stdout.flush()?;
        }
        let Some(event) = event else {
            return Ok(());
        };
        match event["type"].as_str() {
            Some("thread.started") => {
                thread_id = event["thread_id"].as_str().map(str::to_owned);
            }
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                last_message = event["item"]["text"].as_str().map(str::to_owned);
            }
            Some("error") | Some("turn.failed") if output == Output::Text => {
                let message = event["message"]
                    .as_str()
                    .or_else(|| event["error"]["message"].as_str())
                    .unwrap_or("codex reported an error");
                eprintln!("{message}");
            }
            _ => {}
        }
        Ok(())
    })?;
    if output == Output::Text {
        if let Some(message) = &last_message {
            writeln!(stdout, "{message}")?;
            stdout.flush()?;
        }
    }
    if let Some(id) = thread_id {
        report(
            client,
            json!({"provider": "codex", "provider_session_id": id, "cwd": working_dir()}),
        );
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn claude_argv_forces_print_and_stream_json_and_keeps_the_asked_output() {
        let (argv, output) = claude_argv(strings(&["--model", "haiku", "say ok"])).unwrap();
        assert_eq!(
            argv,
            strings(&[
                "-p",
                "--model",
                "haiku",
                "say ok",
                "--output-format",
                "stream-json",
                "--verbose"
            ])
        );
        assert_eq!(output, Output::Text);

        let (argv, output) = claude_argv(strings(&[
            "-p",
            "--output-format",
            "json",
            "--verbose",
            "x",
        ]))
        .unwrap();
        assert_eq!(
            argv,
            strings(&["-p", "--verbose", "x", "--output-format", "stream-json"])
        );
        assert_eq!(output, Output::Json);

        let (_, output) = claude_argv(strings(&["--output-format=stream-json", "x"])).unwrap();
        assert_eq!(output, Output::Stream);
        assert!(claude_argv(strings(&["--output-format", "yaml"])).is_err());
    }

    #[test]
    fn agy_argv_forces_print_and_stream_json_without_verbose() {
        let (argv, output) =
            agy_argv(strings(&["--model", "claude-opus-5-5-high", "say ok"])).unwrap();
        assert_eq!(
            argv,
            strings(&[
                "--model",
                "claude-opus-5-5-high",
                "-p",
                "say ok",
                "--output-format",
                "stream-json"
            ])
        );
        assert_eq!(output, Output::Text);
        let (argv, output) = agy_argv(strings(&["--output-format=json", "-p", "x"])).unwrap();
        assert_eq!(
            argv,
            strings(&["-p", "x", "--output-format", "stream-json"])
        );
        assert_eq!(output, Output::Json);
        let (argv, _) = agy_argv(strings(&["--print=x", "--model", "m"])).unwrap();
        assert_eq!(
            argv,
            strings(&[
                "--print=x",
                "--model",
                "m",
                "--output-format",
                "stream-json"
            ])
        );
        assert!(agy_argv(strings(&["--model", "m", "--sandbox"])).is_err());
        assert!(agy_argv(Vec::new()).is_err());
    }

    #[test]
    fn the_tool_never_inherits_the_calling_seat() {
        let process = tool_process("claude", "claude", &strings(&["-p", "x"]));
        let removed = process
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(removed, SEAT_ENV);

        // SESSION_MANAGER_ID is set inside every sm seat.
        let process = tool_process("agy", "agy", &strings(&["-p", "x"]));
        let removed = process
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        for key in removed.iter().skip(SEAT_ENV.len()) {
            assert!(
                AGY_SEAT_ENV_PREFIXES
                    .iter()
                    .any(|prefix| key.starts_with(prefix)),
                "{key}"
            );
        }
        for (key, _) in env::vars() {
            if AGY_SEAT_ENV_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
            {
                assert!(removed.contains(&key), "{key} kept");
            }
        }
    }

    #[test]
    fn on_path_finds_a_binary_in_any_path_entry() {
        let dir = env::temp_dir().join(format!("sm-run-path-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("codex-fork"), "").unwrap();
        let path = env::join_paths([PathBuf::from("/nonexistent"), dir.clone()]).unwrap();
        assert!(on_path("codex-fork", &path));
        assert!(!on_path("codex-missing", &path));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_argv_adds_exec_and_json_once() {
        let (argv, output) = codex_argv(strings(&["exec", "-m", "gpt", "do it"]));
        assert_eq!(argv, strings(&["exec", "--json", "-m", "gpt", "do it"]));
        assert_eq!(output, Output::Text);
        let (argv, output) = codex_argv(strings(&["--json", "do it"]));
        assert_eq!(argv, strings(&["exec", "--json", "do it"]));
        assert_eq!(output, Output::Stream);
    }

    #[test]
    fn sm_run_parses_tool_flags_as_tool_arguments() {
        let cli = Cli::try_parse_from(["sm", "run", "claude", "--model", "haiku", "-p", "say ok"])
            .unwrap();
        let Command::Run(RunArgs {
            tool: RunTool::Claude(args),
        }) = cli.command
        else {
            panic!("expected sm run claude");
        };
        assert_eq!(args.args, strings(&["--model", "haiku", "-p", "say ok"]));
    }
}
