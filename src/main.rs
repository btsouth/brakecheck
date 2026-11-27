use anyhow::Result;
use brakecheck::config::{Cli, Commands, OutputFormat, RunOptions};
use brakecheck::report::{render_json, render_markdown, render_sarif, render_terminal};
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
                && std::env::var_os("NO_COLOR").is_none()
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
            } => {
                brakecheck::init::run_init(&cli.dir, *github_action, *mcp, *config, *skill)?;
                return Ok(ExitCode::SUCCESS);
            }
            Commands::Recover { dir } => {
                let root = brakecheck::git::find_repo_root(dir).unwrap_or_else(|_| dir.clone());
                let n = brakecheck::schemata::recover_explicit(&root)?;
                if n == 0 {
                    println!("No pending brakecheck journal found.");
                } else {
                    println!("Restored {n} file(s) from brakecheck journal.");
                }
                return Ok(ExitCode::SUCCESS);
            }
            Commands::Demo => {
                brakecheck::demo::run_demo(
                    !cli.no_color
                        && std::env::var_os("NO_COLOR").is_none()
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
    };
    print!("{rendered}");

    if report.gate_passed {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}
