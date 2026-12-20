//! `sm pacer` (sm#2694): register the command the quota pacer launches to
//! spend quota forecast to go unused by the weekly reset, and see what it
//! is doing and why.

use super::*;

#[derive(Args)]
pub(crate) struct PacerArgs {
    #[command(subcommand)]
    command: Option<PacerCommand>,
}

#[derive(Subcommand)]
enum PacerCommand {
    /// Targets, the last hourly tick per account, and recent launches
    Status(PacerJsonArgs),
    /// Register a command for the pacer to launch
    Add(PacerAddArgs),
    /// Stop pacing a target; launches already running finish on their own
    Remove(PacerNameArgs),
    /// Stop launching a target until resumed
    Pause(PacerNameArgs),
    /// Launch a paused target again
    Resume(PacerNameArgs),
    /// Show what a tick would launch now, without launching
    Plan(PacerJsonArgs),
    /// Tick now instead of waiting for the hour
    Tick(PacerJsonArgs),
    /// Spend all of an account's remaining weekly quota by a deadline, for
    /// a reset you will trigger before the natural one
    BurnBy(PacerBurnByArgs),
}

/// Sets a deadline for the provider's active account. From now to the
/// deadline the pacer follows a straight line from the weekly meter's
/// reading now to 100%: while the meter is below the line it fills every
/// free lane of each target (`sm pacer add --lanes`), and while it is at or
/// above the line it starts nothing. It replaces the forecast-based pace for
/// that account and clears itself at the deadline or when the account
/// resets.
#[derive(Args)]
struct PacerBurnByArgs {
    /// claude, codex or agy (agy's 3P bucket, agy_3p_weekly)
    provider: String,
    /// Deadline as an RFC 3339 time, for example 2026-12-10T14:00:00-08:00
    #[arg(required_unless_present = "clear")]
    deadline: Option<String>,
    /// 5-hour meter reading that holds the account (default 80)
    #[arg(long, value_name = "PERCENT")]
    session_hold: Option<f64>,
    /// Drop the deadline and go back to the forecast pace
    #[arg(long, conflicts_with_all = ["deadline", "session_hold"])]
    clear: bool,
}

#[derive(Args)]
struct PacerJsonArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct PacerNameArgs {
    name: String,
}

/// Each launch runs COMMAND in --cwd as a `pacer` queue job (its own slots,
/// outside the general queue). `{model}` in COMMAND becomes the chosen model;
/// the job also gets SM_PACER_MODEL, SM_PACER_PROVIDER, SM_PACER_ACCOUNT,
/// SM_PACER_SEATS, SM_PACER_TARGET and SM_PACER_LAUNCH_ID. A launch counts
/// against the pace while COMMAND runs, so COMMAND should run until its
/// seats finish.
#[derive(Args)]
struct PacerAddArgs {
    name: String,
    /// Claude model rotation, comma-separated; repeat a model to weight it
    /// (for example opus,sonnet,opus,sonnet,fable)
    #[arg(long, value_delimiter = ',')]
    claude: Vec<String>,
    /// Codex model rotation, comma-separated
    #[arg(long, value_delimiter = ',')]
    codex: Vec<String>,
    /// agy model rotation, comma-separated: third-party models such as
    /// claude-opus-5-5-high, paced against agy's 3P bucket (agy_3p_weekly,
    /// held by agy_3p_5h), not its Gemini one. COMMAND is typically
    /// `sm run agy --model {model} ...`
    #[arg(long, value_delimiter = ',')]
    agy: Vec<String>,
    /// Seats one launch runs at once
    #[arg(long, default_value_t = 1)]
    seats: u32,
    /// Run one launch at a time across accounts
    #[arg(long, conflicts_with = "lanes")]
    serial: bool,
    /// Most launches of this target running at once across accounts; the
    /// pacer refills a lane as soon as its launch ends (default: no limit
    /// beyond the pace, and 8 under a burn-by)
    #[arg(long)]
    lanes: Option<u32>,
    /// Stop a launch after this long (for example 6h)
    #[arg(long, default_value = "6h")]
    timeout: String,
    /// Directory COMMAND runs in (default: the current directory)
    #[arg(long)]
    cwd: Option<String>,
    /// Extra environment variable (repeatable); PATH, HOME, USER, LOGNAME,
    /// SHELL, TMPDIR, TERM, LANG and LC_* come from this shell
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env_pairs: Vec<String>,
    /// Change an existing target of this name
    #[arg(long)]
    replace: bool,
    #[arg(trailing_var_arg = true, required = true)]
    command: Vec<String>,
}

pub(crate) fn run_pacer(client: &ApiClient, args: PacerArgs) -> Result<()> {
    match args
        .command
        .unwrap_or(PacerCommand::Status(PacerJsonArgs { json: false }))
    {
        PacerCommand::Status(args) => status(client, args.json),
        PacerCommand::Add(args) => add(client, args),
        PacerCommand::Remove(args) => {
            client.delete_json(
                &format!("/pacer/targets/{}", encode_path_segment(&args.name)),
                json!({}),
            )?;
            println!("Removed pacer target {}.", args.name);
            Ok(())
        }
        PacerCommand::Pause(args) => set_paused(client, &args.name, true),
        PacerCommand::Resume(args) => set_paused(client, &args.name, false),
        PacerCommand::Plan(args) => tick(client, true, args.json),
        PacerCommand::Tick(args) => tick(client, false, args.json),
        PacerCommand::BurnBy(args) => burn_by(client, args),
    }
}

fn burn_by(client: &ApiClient, args: PacerBurnByArgs) -> Result<()> {
    let response = client.post_json(
        "/pacer/burn-by",
        json!({
            "provider": args.provider,
            "burn_by": args.deadline,
            "session_hold_percent": args.session_hold,
            "clear": args.clear,
        }),
    )?;
    if args.clear {
        if response["cleared"] == true {
            println!(
                "Cleared the {} burn-by; the forecast pace applies again.",
                args.provider
            );
        } else {
            println!("No {} burn-by was set.", args.provider);
        }
        return Ok(());
    }
    let burn = &response["burn_by"];
    println!(
        "{}: spending the remaining {:.1} pts of the weekly meter (now {:.1}%) on a straight line to 100% by {}.",
        burn["account_key"].as_str().unwrap_or("?"),
        100.0 - burn["start_percent"].as_f64().unwrap_or(0.0),
        burn["start_percent"].as_f64().unwrap_or(0.0),
        burn["burn_by"].as_str().unwrap_or("?"),
    );
    println!(
        "Targets fill their lanes while the meter is below the line; the 5-hour meter holds at {:.0}%. `sm pacer status` shows the line.",
        burn["session_hold_percent"].as_f64().unwrap_or(80.0)
    );
    Ok(())
}

fn add(client: &ApiClient, args: PacerAddArgs) -> Result<()> {
    let cwd = match args.cwd {
        Some(cwd) => fs::canonicalize(&cwd).with_context(|| format!("no directory {cwd}"))?,
        None => env::current_dir()?,
    };
    let mut rotations = BTreeMap::new();
    for (provider, models) in [
        ("claude", args.claude),
        ("codex", args.codex),
        ("agy", args.agy),
    ] {
        let models = models
            .into_iter()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty())
            .collect::<Vec<_>>();
        if !models.is_empty() {
            rotations.insert(provider, models);
        }
    }
    if rotations.is_empty() {
        bail!("give a model rotation with --claude, --codex and/or --agy");
    }
    let env = apply_queue_environment_overrides(captured_queue_environment(), args.env_pairs)?;
    let response = client.post_json(
        "/pacer/targets",
        json!({
            "replace": args.replace,
            "target": {
                "name": args.name,
                "cwd": cwd.to_string_lossy(),
                "argv": args.command,
                "env": env,
                "seats": args.seats,
                "serial": args.serial,
                "lanes": args.lanes,
                "timeout_seconds": parse_duration_seconds(&args.timeout)?,
                "rotations": rotations,
            },
        }),
    )?;
    println!("Pacer target {} registered.", args.name);
    print_target(&response["target"]);
    println!(
        "The pacer ticks hourly and refills a lane when its launch ends. `sm pacer plan` shows what it would launch now."
    );
    Ok(())
}

fn set_paused(client: &ApiClient, name: &str, paused: bool) -> Result<()> {
    let response = client.post_json(
        &format!("/pacer/targets/{}/paused", encode_path_segment(name)),
        json!({ "paused": paused }),
    )?;
    print_target(&response["target"]);
    Ok(())
}

fn tick(client: &ApiClient, dry_run: bool, json: bool) -> Result<()> {
    let plan = client.post_json("/pacer/tick", json!({ "dry_run": dry_run }))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    println!(
        "{} at {}",
        if dry_run {
            "Plan (nothing launched)"
        } else {
            "Tick"
        },
        clock(plan["generated_at"].as_str().unwrap_or_default())
    );
    print_plan(&plan);
    Ok(())
}

fn status(client: &ApiClient, json: bool) -> Result<()> {
    let status = client.get_json("/pacer")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    let targets = status["targets"].as_array().cloned().unwrap_or_default();
    if targets.is_empty() {
        println!("No pacer targets. Register one with `sm pacer add`.");
        return Ok(());
    }
    match status["last_tick"].as_object() {
        Some(_) => {
            println!(
                "Last tick {} · ticks hourly and on each finished launch",
                clock(
                    status["last_tick"]["generated_at"]
                        .as_str()
                        .unwrap_or_default()
                )
            );
            print_plan(&status["last_tick"]);
        }
        None => println!("No tick yet; the first runs within a minute of registering."),
    }
    println!("\nTargets");
    for target in &targets {
        print_target(target);
    }
    for burn in status["burn_bys"].as_array().into_iter().flatten() {
        println!(
            "\nBurn-by: {} {} → 100% by {} (line starts at {:.1}%, 5-hour hold {:.0}%)",
            burn["provider"].as_str().unwrap_or("?"),
            burn["account_key"].as_str().unwrap_or("?"),
            burn["burn_by"].as_str().unwrap_or("?"),
            burn["start_percent"].as_f64().unwrap_or(0.0),
            burn["session_hold_percent"].as_f64().unwrap_or(80.0),
        );
    }
    let launches = status["recent_launches"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !launches.is_empty() {
        println!("\nRecent launches");
        for launch in launches {
            let state = launch["error"]
                .as_str()
                .map(|error| format!("failed to start: {error}"))
                .or_else(|| launch["ended_state"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "in flight".to_owned());
            println!(
                "  {} {} {} · {} · {}",
                clock(launch["launched_at"].as_str().unwrap_or_default()),
                launch["target"].as_str().unwrap_or("?"),
                launch["model"].as_str().unwrap_or("?"),
                state,
                launch["job_id"].as_str().unwrap_or("no job"),
            );
        }
    }
    Ok(())
}

fn print_plan(plan: &Value) {
    for account in plan["accounts"].as_array().into_iter().flatten() {
        println!("{}", plan_lines(account).join("\n"));
    }
}

fn plan_lines(account: &Value) -> Vec<String> {
    let key = account["account_key"].as_str().unwrap_or("?");
    let name = account["label"].as_str().unwrap_or(key);
    let launches = account["launches"].as_array().cloned().unwrap_or_default();
    let mut lines = vec![format!(
        "\n{name} · {} · {} launched · {} in flight",
        account["status"].as_str().unwrap_or("?").to_uppercase(),
        launches.len(),
        account["in_flight"].as_u64().unwrap_or(0),
    )];
    for reason in account["reasons"].as_array().into_iter().flatten() {
        lines.push(format!("  why: {}", reason.as_str().unwrap_or("?")));
    }
    if let Some(burn) = account["burn_by"].as_object() {
        let number = |key: &str| burn.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        lines.push(format!(
            "  burn-by {} ({:.1} h left): line {:.1}% → 100%, now calls for {:.1}%; meter {:.1}% · {}",
            clock(burn.get("burn_by").and_then(Value::as_str).unwrap_or_default()),
            number("hours_left"),
            number("start_percent"),
            number("schedule_percent"),
            number("meter_percent"),
            if burn.get("ahead") == Some(&Value::Bool(true)) {
                "ahead, starting nothing"
            } else {
                "behind, filling lanes"
            }
        ));
        if let Some(projected) = burn.get("projected_percent").and_then(Value::as_f64) {
            let room = burn
                .get("room_for_launches")
                .and_then(Value::as_u64)
                .map(|room| format!("; room for {room} more launch(es)"))
                .unwrap_or_default();
            lines.push(format!(
                "  climbing {:.1} pts/h: {projected:.1}% in {:.0} min, line then {:.1}%{room}",
                number("climb_points_per_hour"),
                sm_server::quota_pacer::BURN_BY_LOOKAHEAD_HOURS * 60.0,
                number("lookahead_schedule_percent"),
            ));
        }
    }
    for window in account["windows"].as_array().into_iter().flatten() {
        let number = |key: &str| window[key].as_f64().unwrap_or(0.0);
        lines.push(format!(
            "  {}: {:.1} pts projected free × {:.0}% of week seen = {:.1} pts over {:.0} h → pace {:.3} pts/h, in flight {:.3}",
            window["window_scope"]
                .as_str()
                .map(|scope| format!("{} ({scope})", window["window_kind"].as_str().unwrap_or("?")))
                .unwrap_or_else(|| window["window_kind"].as_str().unwrap_or("?").to_owned()),
            number("projected_free_points"),
            number("week_fraction_observed") * 100.0,
            number("cautious_free_points"),
            number("hours_to_reset"),
            number("pace_points_per_hour"),
            number("in_flight_points_per_hour"),
        ));
    }
    for launch in &launches {
        lines.push(format!(
            "  launch: {} {} · {} seat(s) · {:.3} pts/h",
            launch["target"].as_str().unwrap_or("?"),
            launch["model"].as_str().unwrap_or("?"),
            launch["seats"].as_u64().unwrap_or(1),
            launch["points_per_hour"].as_f64().unwrap_or(0.0),
        ));
    }
    for note in account["notes"].as_array().into_iter().flatten() {
        lines.push(format!("  note: {}", note.as_str().unwrap_or("?")));
    }
    lines
}

fn print_target(target: &Value) {
    let name = target["name"].as_str().unwrap_or("?");
    let rotations = target["rotations"]
        .as_object()
        .map(|rotations| {
            rotations
                .iter()
                .map(|(provider, models)| {
                    let models = models
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    let next = target["cursors"][provider].as_u64().unwrap_or(0) as usize;
                    format!(
                        "{provider}: {} (next {})",
                        models.join(","),
                        models.get(next % models.len().max(1)).unwrap_or(&"?")
                    )
                })
                .collect::<Vec<_>>()
                .join(" · ")
        })
        .unwrap_or_default();
    let lanes = if target["serial"] == true {
        " · serial".to_owned()
    } else {
        target["lanes"]
            .as_u64()
            .map(|lanes| format!(" · {lanes} lane(s)"))
            .unwrap_or_default()
    };
    println!(
        "  {name} · {} seat(s){lanes} · {rotations}",
        target["seats"].as_u64().unwrap_or(1),
    );
    let argv = target["argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    println!("    {} $ {argv}", target["cwd"].as_str().unwrap_or("?"));
    if let Some(reason) = target["paused_reason"].as_str() {
        println!("    PAUSED: {reason}");
    }
}

/// Local HH:MM of an RFC 3339 time; the input when it does not parse.
fn clock(value: &str) -> String {
    OffsetDateTime::parse(value, &Rfc3339)
        .ok()
        .map(|at| {
            let local = time::UtcOffset::current_local_offset()
                .map(|offset| at.to_offset(offset))
                .unwrap_or(at);
            format!("{:02}:{:02}", local.hour(), local.minute())
        })
        .unwrap_or_else(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_lines_show_the_pace_arithmetic_launches_and_reasons() {
        let account = json!({
            "account_key": "claude:a", "label": null, "status": "spending", "in_flight": 1,
            "reasons": [],
            "notes": ["session_5h: not published this window; not required"],
            "windows": [{
                "window_kind": "weekly_all", "window_scope": null,
                "projected_free_points": 30.0, "week_fraction_observed": 2.0 / 7.0,
                "cautious_free_points": 8.571, "hours_to_reset": 120.0,
                "pace_points_per_hour": 0.0714, "in_flight_points_per_hour": 0.02,
            }],
            "launches": [{"target": "rounds", "model": "claude-opus-5-5", "seats": 1, "points_per_hour": 0.01}],
        });
        assert_eq!(
            plan_lines(&account),
            [
                "\nclaude:a · SPENDING · 1 launched · 1 in flight",
                "  weekly_all: 30.0 pts projected free × 29% of week seen = 8.6 pts over 120 h → pace 0.071 pts/h, in flight 0.020",
                "  launch: rounds claude-opus-5-5 · 1 seat(s) · 0.010 pts/h",
                "  note: session_5h: not published this window; not required",
            ]
        );
        let holding = json!({
            "account_key": "codex:b", "status": "holding", "in_flight": 0,
            "reasons": ["codex_10080: no forecast yet (needs an hour of the week)"],
            "windows": [], "launches": [], "notes": [],
        });
        assert_eq!(
            plan_lines(&holding)[1],
            "  why: codex_10080: no forecast yet (needs an hour of the week)"
        );
    }

    #[test]
    fn pacer_cli_parses_add_with_rotations_and_a_trailing_command() {
        let cli = Cli::try_parse_from([
            "sm",
            "pacer",
            "add",
            "rounds",
            "--claude",
            "claude-opus-5-5,claude-sonnet-5-5",
            "--serial",
            "--seats",
            "2",
            "--",
            "fr",
            "rounds",
            "--model",
            "{model}",
        ])
        .unwrap();
        let Command::Pacer(PacerArgs {
            command: Some(PacerCommand::Add(args)),
        }) = cli.command
        else {
            panic!("expected pacer add");
        };
        assert_eq!(args.claude, ["claude-opus-5-5", "claude-sonnet-5-5"]);
        assert!(args.codex.is_empty());
        assert!(args.serial);
        assert_eq!(args.seats, 2);
        assert_eq!(args.command, ["fr", "rounds", "--model", "{model}"]);
        assert!(Cli::try_parse_from(["sm", "pacer"]).is_ok());

        let cli = Cli::try_parse_from([
            "sm",
            "pacer",
            "add",
            "agy-rounds",
            "--agy",
            "claude-opus-5-5-high,claude-sonnet-5-5-high",
            "--",
            "sm",
            "run",
            "agy",
            "--model",
            "{model}",
        ])
        .unwrap();
        let Command::Pacer(PacerArgs {
            command: Some(PacerCommand::Add(args)),
        }) = cli.command
        else {
            panic!("expected pacer add");
        };
        assert_eq!(args.agy, ["claude-opus-5-5-high", "claude-sonnet-5-5-high"]);
        assert!(args.claude.is_empty());
    }
}
