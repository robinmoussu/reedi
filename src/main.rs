#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use reedi::Drawing;
use reedi::cli;
use reedi::cli::Cli;
use reedi::config;
use reedi::config::UnknownSetting;
use reedi::date::DateDisplay;
use reedi::date::DateFormat;
use reedi::date::Environment;
use reedi::git;
use reedi::log;
use reedi::settings::Settings;
use reedi::theme;
use reedi::theme::ColorEnvironment;
use reedi::theme::Theme;
use reedi_gix_compat::locale::Locale;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reedi: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    let cli = Cli::parse();
    if cli.help_hidden {
        print!("{}", cli::hidden_help());
        return Ok(());
    }
    // Loaded in the background while the settings are read.
    let revisions = log::revisions_stream(&cli, &std::env::current_dir()?)?;
    let (settings, unknown_settings) = settings(&cli)?;
    let sent_keys = cli.send_keys.unwrap_or_default().0;
    let drawing = if cli.draw_every_key {
        Drawing::EveryKey
    } else {
        Drawing::Seen
    };
    let timing = reedi::run(
        revisions,
        &settings,
        unknown_settings,
        sent_keys,
        drawing,
        start,
    )?;
    if let Some(path) = cli.timing {
        fs::write(path, timing.to_json())?;
    }
    Ok(())
}

/// The path of the config file, and its unrecognized settings (at least one).
type UnknownSettings = (PathBuf, Vec<UnknownSetting>);

/// The settings, read from the command line and the config file, and the path and unrecognized
/// settings of the config file, if there are any.
///
/// If neither `--color` nor the environment disables colors and the colorscheme is unset, the
/// terminal background is detected before entering the alternate screen.
///
/// Fails if the config file cannot be used.
fn settings(cli: &Cli) -> Result<(Settings, Option<UnknownSettings>), Box<dyn Error>> {
    let path = config::file_path()
        .ok_or("cannot locate the config file: no $XDG_CONFIG_HOME nor home directory")?;
    let file = config::read(&path)?;
    let settings = Settings {
        theme: Theme::from_color_mode_and_colorscheme(
            cli.color_mode,
            ColorEnvironment::current(),
            file.config.colorscheme,
            theme::detect,
        ),
        dates: dates(cli)?,
    };
    let unknown_settings = if file.unknown_settings.is_empty() {
        None
    } else {
        Some((path, file.unknown_settings))
    };
    Ok((settings, unknown_settings))
}

/// How dates are displayed: with `--date-format`, otherwise the `log.date` git setting, otherwise
/// `human`.
fn dates(cli: &Cli) -> Result<DateDisplay, Box<dyn Error>> {
    let format = match &cli.date_format {
        Some(format) => format.clone(),
        None => git::log_date(&std::env::current_dir()?)?.unwrap_or(DateFormat::HUMAN),
    };
    Ok(DateDisplay {
        format,
        environment: Environment {
            now: cli.now()?,
            locale: Locale::from_environment(),
        },
    })
}
