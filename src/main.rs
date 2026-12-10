#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use reedi::Drawing;
use reedi::SentEvents;
use reedi::Timing;
use reedi::cli;
use reedi::cli::Cli;
use reedi::cli::GrammarAction;
use reedi::config;
use reedi::config::Colorscheme;
use reedi::config::Config;
use reedi::config::ConfigError;
use reedi::config::Problem;
use reedi::config::UnknownSetting;
use reedi::date::DateDisplay;
use reedi::date::DateFormat;
use reedi::date::Environment;
use reedi::git;
use reedi::log;
use reedi::settings::DEFAULT_EXPAND_CONTEXT;
use reedi::settings::Settings;
use reedi::state;
use reedi::syntax;
use reedi::syntax::SyntaxSettings;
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
    if let Some(action) = cli.grammar {
        let runtime = syntax::runtime()
            .ok_or("cannot locate the runtime directory: no $XDG_DATA_HOME nor home directory")?;
        // The grammars that failed in the background are tried again by reedi from now on.
        let mut state = state::read();
        if !state.failed_grammars.is_empty() {
            state.failed_grammars.clear();
            state::write(&state);
        }
        return match action {
            GrammarAction::Fetch => syntax::fetch_grammars(&runtime),
            GrammarAction::Build => syntax::build_grammars(&runtime),
        };
    }
    // Loaded in the background while the settings are read.
    let revisions = log::revisions_stream(&cli, &std::env::current_dir()?)?;
    let (settings, unknown_settings) = settings(&cli)?;
    let sent_events = SentEvents::new(
        cli.send_keys.unwrap_or_default().0,
        cli.send_keys_after_parse.unwrap_or_default().0,
    );
    let drawing = if cli.draw_every_key {
        Drawing::EveryKey
    } else {
        Drawing::Seen
    };
    let timing_path = cli.timing;
    // The work in the background is not waited for.
    let quit = |timing: Timing| {
        let written = timing_path.map_or(Ok(()), |path| fs::write(path, timing.to_json()));
        match written {
            Ok(()) => process::exit(0),
            Err(error) => {
                eprintln!("reedi: {error}");
                process::exit(1)
            }
        }
    };
    match reedi::run(
        revisions,
        &settings,
        unknown_settings,
        sent_events,
        drawing,
        start,
        quit,
    )? {}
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
    let theme = Theme::from_color_mode_and_colorscheme(
        cli.color_mode,
        ColorEnvironment::current(),
        file.config.colorscheme,
        theme::detect,
    );
    let syntax = syntax_settings(&file.config, theme.colorscheme).map_err(|error| ConfigError {
        path: path.clone(),
        problem: Problem::Invalid(error.to_string()),
    })?;
    let settings = Settings {
        theme,
        syntax,
        dates: dates(cli)?,
        expand_context: file
            .config
            .expand_context
            .map_or(DEFAULT_EXPAND_CONTEXT, NonZeroUsize::get),
    };
    let unknown_settings = if file.unknown_settings.is_empty() {
        None
    } else {
        Some((path, file.unknown_settings))
    };
    Ok((settings, unknown_settings))
}

/// What the syntax is computed with, for the reedi `colorscheme` (see [`syntax::theme()`]): without
/// colors in monochrome or without theme, `None` without runtime directory. If the missing grammars
/// are built (`build-grammars`, by default), the built-in queries and themes are written first.
///
/// Fails if `syntax-theme` names no theme.
fn syntax_settings(
    config: &Config,
    colorscheme: Colorscheme,
) -> Result<Option<SyntaxSettings>, syntax::UnknownThemeError> {
    let Some(runtime) = syntax::runtime() else {
        return Ok(None);
    };
    let build_grammars = config.build_grammars.unwrap_or(true);
    if build_grammars {
        // Without them, there are no syntax colors.
        let _ = runtime.write_built_in_files();
    }
    let loader = syntax::theme_loader(&runtime);
    let theme = match syntax::theme(
        config.syntax_theme.as_ref(),
        colorscheme,
        syntax::helix_theme,
        &loader,
    ) {
        Ok(theme) => theme,
        Err(error) if config.syntax_theme.is_some() => return Err(error),
        // The default themes are missing if the built-in files are not written.
        Err(_) => None,
    };
    Ok(Some(SyntaxSettings { runtime, theme, build_grammars }))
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
