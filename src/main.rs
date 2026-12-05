use anyhow::{Context, Result};
use brakecheck::WholeRepoAuditOptions;
use brakecheck::config::{AcceptedSurvivorsFile, Cli, Commands, OutputFormat, RunOptions};
use brakecheck::report::{
    render_audit_github_annotations, render_audit_json, render_audit_markdown_all,
    render_audit_sarif, render_audit_terminal, render_github_annotations, render_json,
    render_markdown, render_sarif, render_terminal,
};
use clap::Parser;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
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
            Commands::Audit {
                paths,
                dir,
                format,
                output,
                fail_on_hollow,
                fail_under,
                github_annotations,
                no_color,
                all,
                include_suppressions,
            } => {
                let audit_dir =
                    if dir == std::path::Path::new(".") && cli.dir != std::path::Path::new(".") {
                        cli.dir.clone()
                    } else {
                        dir.clone()
                    };
                let eff_fail_on_hollow = *fail_on_hollow || cli.fail_on_hollow;
                let eff_fail_under = (*fail_under).or(cli.fail_under);
                let eff_github_annotations = *github_annotations || cli.github_annotations;
                let eff_all = *all || cli.all;
                let eff_output = output.as_ref().or(cli.output.as_ref());
                let eff_format =
                    if *format == OutputFormat::Terminal && cli.format != OutputFormat::Terminal {
                        cli.format
                    } else {
                        *format
                    };
                let report = brakecheck::run_whole_repo_audit(&WholeRepoAuditOptions {
                    dir: audit_dir,
                    paths: paths.clone(),
                    fail_on_hollow: eff_fail_on_hollow,
                    fail_under: eff_fail_under,
                    include_suppressions: *include_suppressions,
                })
                .inspect_err(|_| warn_existing_report(eff_output.map(|path| path.as_path())))?;
                let use_color = !*no_color
                    && !cli.no_color
                    && !brakecheck::config::no_color_env_set()
                    && std::io::IsTerminal::is_terminal(&std::io::stdout())
                    && eff_output.is_none();
                let rendered = match eff_format {
                    OutputFormat::Terminal => render_audit_terminal(&report, eff_all, use_color),
                    OutputFormat::Json => render_audit_json(&report),
                    OutputFormat::Markdown => render_audit_markdown_all(&report, eff_all),
                    OutputFormat::Sarif => render_audit_sarif(&report),
                    OutputFormat::Github => render_audit_github_annotations(&report),
                };
                if let Some(out_path) = eff_output {
                    write_report(out_path, &rendered)?;
                } else {
                    print!("{rendered}");
                }
                if eff_github_annotations && eff_format != OutputFormat::Github {
                    let annotations = render_audit_github_annotations(&report);
                    if eff_output.is_some() {
                        print!("{annotations}");
                    } else {
                        eprint!("{annotations}");
                    }
                }
                return Ok(if report.gate_passed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                });
            }
            Commands::Accept {
                key,
                finding,
                reason,
                file,
                dir,
            } => {
                let accept_dir =
                    if dir == std::path::Path::new(".") && cli.dir != std::path::Path::new(".") {
                        cli.dir.clone()
                    } else {
                        dir.clone()
                    };
                let start = std::fs::canonicalize(&accept_dir).unwrap_or(accept_dir);
                let root = brakecheck::git::find_repo_root(&start).unwrap_or(start);
                if let Some(fkey) = finding {
                    if reason.trim().is_empty() {
                        anyhow::bail!("--reason cannot be empty when accepting a finding");
                    }
                    let Some(found) = brakecheck::find_acceptable_finding(&root, fkey)? else {
                        eprintln!(
                            "error: no acceptable audit finding with key [{}]. Run `brakecheck audit` to see the keys.",
                            fkey.trim().to_ascii_lowercase()
                        );
                        return Ok(ExitCode::from(2));
                    };
                    let path = AcceptedSurvivorsFile::add_finding_entry(&root, &found, reason)?;
                    println!(
                        "Accepted {} finding [{}] for test \"{}\" in {} (reason: {}), written to {}",
                        found.kind.as_str(),
                        found.key.as_deref().unwrap_or_default(),
                        found.test_name,
                        found.file,
                        reason.trim(),
                        path.display()
                    );
                    return Ok(ExitCode::SUCCESS);
                }
                let key = key.as_deref().unwrap_or_default();
                let path = AcceptedSurvivorsFile::add_entry(&root, key, file.clone(), reason)?;
                println!(
                    "Accepted mutant [{}] in {} (reason: {})",
                    key.trim().to_ascii_lowercase(),
                    path.display(),
                    reason.trim()
                );
                return Ok(ExitCode::SUCCESS);
            }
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
    let report = match brakecheck::run_pipeline(&opts) {
        Ok(report) => report,
        Err(err) => {
            if brakecheck::tests_were_started() {
                warn_existing_report(opts.output_path.as_deref());
            }
            return Err(err);
        }
    };

    let rendered = match opts.format {
        OutputFormat::Terminal => render_terminal(&report, opts.show_all, opts.use_color),
        OutputFormat::Json => render_json(&report),
        OutputFormat::Markdown => render_markdown(&report),
        OutputFormat::Sarif => render_sarif(&report),
        OutputFormat::Github => render_github_annotations(&report),
    };

    if let Some(ref out_path) = opts.output_path {
        write_report(out_path, &rendered)?;
        if report.cache_hit {
            eprintln!(
                "brakecheck: wrote {} from cached results; no tests ran (pass --no-cache to run them)",
                out_path.display()
            );
        }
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

fn write_report(path: &Path, rendered: &str) -> Result<()> {
    let report_context = || format!("write report to {}", path.display());
    let existing_permissions = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            // Check write access to the existing report without truncating it.
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .with_context(report_context)?;
            Some(metadata.permissions())
        }
        Ok(_) => anyhow::bail!(
            "report destination is not a regular file: {}",
            path.display()
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(report_context),
    };

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(report_context)?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(".brakecheck-report-");
    #[cfg(unix)]
    if existing_permissions.is_none() {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder.tempfile_in(parent).with_context(report_context)?;
    temporary
        .write_all(rendered.as_bytes())
        .with_context(report_context)?;
    if let Some(permissions) = existing_permissions {
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            fs::Permissions::from_mode(permissions.mode() & 0o777)
        };
        temporary
            .as_file()
            .set_permissions(permissions)
            .with_context(report_context)?;
    }
    temporary
        .as_file()
        .sync_all()
        .with_context(report_context)?;
    temporary.persist(path).with_context(report_context)?;
    Ok(())
}

fn warn_existing_report(path: Option<&std::path::Path>) {
    if let Some(path) = path
        && std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir())
    {
        eprintln!(
            "brakecheck: {} was left unchanged; this run wrote no report",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_creates_parent_and_replaces_previous_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/report.json");
        write_report(&path, "longer report").unwrap();
        write_report(&path, "short").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"short");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn report_preserves_regular_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.md");
        fs::write(&path, "old report").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        write_report(&path, "new report").unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(fs::read(&path).unwrap(), b"new report");
    }

    #[cfg(unix)]
    #[test]
    fn report_refuses_symlink_destination_and_preserves_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("original.md");
        let path = dir.path().join("report.md");
        fs::write(&target, "old report").unwrap();
        symlink(&target, &path).unwrap();

        assert!(write_report(&path, "new report").is_err());
        assert_eq!(fs::read_link(&path).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"old report");
    }
}
