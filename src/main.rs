use anyhow::Result;
use brakecheck::config::{Cli, Commands, OutputFormat, RunOptions};
use brakecheck::report::{
    render_github_annotations, render_json, render_markdown, render_sarif, render_terminal,
};
use clap::Parser;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("brakecheck: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();

    if cli.demo {
        brakecheck::demo::run_demo(
            !cli.no_color
                && !brakecheck::config::no_color_env_set()
                && std::io::IsTerminal::is_terminal(&std::io::stdout()),
        )?;
        return Ok(ExitCode::SUCCESS);
    }

    if let Some(cmd) = &cli.command {
        match cmd {
            Commands::Mcp => {
                brakecheck::mcp::serve_stdio()?;
                return Ok(ExitCode::SUCCESS);
            }
            Commands::Init {
                github_action,
                mcp,
                config,
                skill,
                claude_hook,
                pre_push,
                force,
            } => {
                brakecheck::init::run_init(
                    &cli.dir,
                    *github_action,
                    *mcp,
                    *config,
                    *skill,
                    *claude_hook,
                    *pre_push,
                    *force,
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            Commands::Recover { dir, force } => {
                let root = brakecheck::git::find_repo_root(dir).unwrap_or_else(|_| dir.clone());
                let rep = brakecheck::schemata::recover_explicit(&root, *force)?;
                if rep.restored == 0 && rep.skipped.is_empty() && !rep.cleared_lock {
                    println!("No pending brakecheck journal or lock found.");
                } else {
                    if rep.restored > 0 {
                        println!("Restored {} file(s) from brakecheck journal.", rep.restored);
                    }
                    if rep.cleared_lock {
                        println!("Cleared stale .brakecheck/lock.");
                    }
                    if !rep.skipped.is_empty() {
                        println!(
                            "Skipped {} externally modified file(s) ({}); pass `brakecheck recover --force` to overwrite from backups.",
                            rep.skipped.len(),
                            rep.skipped.join(", ")
                        );
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            Commands::Demo => {
                brakecheck::demo::run_demo(
                    !cli.no_color
                        && !brakecheck::config::no_color_env_set()
                        && std::io::IsTerminal::is_terminal(&std::io::stdout()),
                )?;
                return Ok(ExitCode::SUCCESS);
            }
        }
    }

    let opts = RunOptions::from_cli(&cli)?;
    let report = brakecheck::run_pipeline(&opts)?;

    let rendered = match opts.format {
        OutputFormat::Terminal => render_terminal(&report, opts.show_all, opts.use_color),
        OutputFormat::Json => render_json(&report),
        OutputFormat::Markdown => render_markdown(&report),
        OutputFormat::Sarif => render_sarif(&report),
        OutputFormat::Github => render_github_annotations(&report),
    };

    if let Some(ref out_path) = opts.output_path {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out_path, &rendered)?;
    } else {
        print!("{rendered}");
    }

    if opts.github_annotations && opts.format != OutputFormat::Github {
        let annotations = render_github_annotations(&report);
        if opts.output_path.is_some() {
            print!("{annotations}");
        } else {
            eprint!("{annotations}");
        }
    }

    if report.gate_passed {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}
