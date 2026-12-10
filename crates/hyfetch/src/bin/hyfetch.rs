use std::borrow::Cow;
use std::cmp;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, IsTerminal as _, Read as _, Write};
use std::iter;
use std::iter::zip;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
#[cfg(feature = "macchina")]
use std::str::FromStr;

use aho_corasick::AhoCorasick;
use anyhow::{Context as _, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use deranged::RangedU8;
use enterpolation::bspline::BSpline;
use enterpolation::{Curve as _, Generator as _};
use hyfetch::ascii::RawAsciiArt;
use hyfetch::ascii::NormalizedAsciiArt;
use hyfetch::cli_options::options;
use hyfetch::color_util::{
    clear_screen, color, printc, ContrastGrayscale as _, ForegroundBackground, Lightness,
    NeofetchAsciiIndexedColor, PresetIndexedColor, Theme as _, ToAnsiString as _,
};
use hyfetch::distros::Distro;
#[cfg(feature = "macchina")]
use hyfetch::models::Palette;
use hyfetch::models::{Config, PresetValue, build_hex_color_profile};
#[cfg(feature = "macchina")]
use hyfetch::neofetch_util::macchina_path;
use hyfetch::neofetch_util::{self, add_pkg_path, fastfetch_path, get_distro_ascii, get_distro_name, literal_input, ColorAlignment, NEOFETCH_COLORS_AC, NEOFETCH_COLOR_PATTERNS, TEST_ASCII};
use hyfetch::color_profile::{AssignLightness, ColorProfile};
use hyfetch::presets::{Preset};
use hyfetch::{pride_month, printc};
use hyfetch::types::{AnsiMode, Backend, TerminalTheme};
use hyfetch::utils::{get_cache_path, input, DrainStdinOnDrop};
use hyfetch::font_logo::get_font_logo;
use indexmap::{IndexMap, IndexSet};
use itertools::Itertools as _;
use palette::{LinSrgb, Srgb};
use serde::Serialize as _;
use serde_json::ser::PrettyFormatter;
use strum::{EnumCount as _, VariantArray, VariantNames};
use terminal_colorsaurus::{background_color, QueryOptions};
use terminal_size::{terminal_size, Height, Width};
use time::{Month, OffsetDateTime};
use tracing::debug;

pub use hyfetch::ascii::get_random_alignment;

fn main() -> Result<()> {
    // Eat late terminal responses (e.g. OSC color query replies) on every exit
    // path so they don't get typed into the shell after hyfetch finishes.
    let _drain_stdin = DrainStdinOnDrop;

    add_pkg_path().expect("failed to add pkg path");

    #[cfg(windows)]
    if let Err(err) = enable_ansi_support::enable_ansi_support() {
        debug!(%err, "could not enable ANSI escape code support");
    }

    let options = options().run();

    // Read ascii file first to avoid any issues with file descriptors being closed by other operations, and to allow CLI arguments to override config. (https://github.com/hykilpikonna/hyfetch/issues/475)
    let cli_ascii = if let Some(path) = &options.ascii_file {
        Some(RawAsciiArt {
            asc: fs::read_to_string(path).with_context(|| format!("failed to read ascii from {path:?}"))?,
            fg: Vec::new(),
        })
    } else {
        None
    };

    let debug_mode = options.debug;

    init_tracing_subsriber(debug_mode).context("failed to init tracing subscriber")?;

    debug!(?options, "CLI options");

    // Use a custom distro
    let distro = options.distro.as_ref();

    let backend = options.backend.unwrap_or_else(|| {
        if fastfetch_path().is_ok() { Backend::Fastfetch } else { Backend::Neofetch }
    });

    if options.test_print {
        println!("{asc}", asc = get_distro_ascii(distro, backend)?.asc);
        return Ok(());
    }

    if options.print_font_logo {
        println!("{}", get_font_logo(backend)?);
        return Ok(());
    }

    let config = if options.config {
        create_config(&options.config_file, distro, backend, debug_mode)
            .context("failed to create config")?
    } else if let Some(config) =
        load_config(&options.config_file).context("failed to load config")?
    {
        config
    } else {
        create_config(&options.config_file, distro, backend, debug_mode)
            .context("failed to create config")?
    };

    let color_mode = options.mode.unwrap_or(config.mode);
    let auto_detect_light_dark = options
        .auto_detect_light_dark
        .unwrap_or_else(|| config.auto_detect_light_dark.unwrap_or(false));
    let theme = if auto_detect_light_dark {
        let res = det_bg();
        res?.map(|bg| bg.theme())
            .unwrap_or(config.light_dark.unwrap_or_default())
    } else {
        config.light_dark.unwrap_or_default()
    };

    // Check if it's June (pride month)
    let now =
        OffsetDateTime::now_local().context("failed to get current datetime in local timezone")?;
    let cache_path = get_cache_path().context("failed to get cache path")?;
    let june_path = cache_path.join(format!("animation-displayed-{year}", year = now.year()));
    let show_pride_month = options.june
        || now.month() == Month::June
            && !june_path.is_file()
            && io::stdin().is_terminal()
            && io::stdout().is_terminal();

    if show_pride_month && !config.pride_month_disable {
        pride_month::start_animation(color_mode).context("failed to draw pride month animation")?;
        println!("\nHappy pride month!\n(You can always view the animation again with `hyfetch --june`)\n");

        if !june_path.is_file() && !options.june {
            File::create(&june_path)
                .with_context(|| format!("failed to create file {june_path:?}"))?;
        }
    }

    // Use a custom distro
    let distro = options.distro.as_ref().or(config.distro.as_ref());

    let backend = options.backend.unwrap_or(config.backend);
    let args = options.args.as_ref().or(config.args.as_ref());
    #[cfg(feature = "macchina")]
    let palette_glyph: Option<&String> = options.palette_glyph.as_ref().or(config.palette_glyph.as_ref());
    #[cfg(feature = "macchina")]
    let palette_type: Option<&String> = options.palette_type.as_ref().or(config.palette_type.as_ref());
    #[cfg(feature = "macchina")]
    let palette: Option<Palette> = if let Some(glyph) = palette_glyph {
        if let Some(type_str) = palette_type {
            if let Ok(mut parsed_type) = Palette::from_str(type_str) {
                parsed_type.get_glyph_mut().push_str(glyph);
                Some(parsed_type)
            } else { Some(Palette::Full(glyph.to_owned())) }
        } else { Some(Palette::Full(glyph.to_owned())) }
    } else { None };

    #[cfg(not(feature = "macchina"))]
    let palette: Option<&String> = None;

    fn parse_preset_string(preset_string: &str, config: &Config) -> Result<ColorProfile> {
        if preset_string.contains('#') {
            let colors: Vec<String> = preset_string
                .split(',')
                .map(|s| s.trim().to_owned())
                .collect();
            let color_profile = build_hex_color_profile(&colors)
                .context("failed to create color profile from hex")?;
            return Ok(color_profile);
        }

        let mut preset_profiles: HashMap<String, ColorProfile> = <Preset as VariantArray>::VARIANTS
            .iter()
            .map(|preset| (preset.as_ref().to_owned(), preset.color_profile()))
            .collect();
        preset_profiles.extend(config.custom_preset_profiles()?);

        if preset_string.contains(',') {
            let presets: Vec<&str> = preset_string.split(',').map(|s| s.trim()).collect();
            let mut rng = fastrand::Rng::new();
            let selected_index = rng.usize(0..presets.len());
            return parse_preset_string(presets[selected_index], config);
        }

        if preset_string == "random" {
            let presets: Vec<ColorProfile> = preset_profiles.values().cloned().collect();
            if presets.is_empty() {
                return Err(anyhow::anyhow!("preset iterator should not be empty"));
            }
            let mut rng = fastrand::Rng::new();
            let selected_index = rng.usize(0..presets.len());
            return Ok(presets[selected_index].clone());
        }

        if let Some(color_profile) = preset_profiles.get(preset_string) {
            Ok(color_profile.clone())
        } else {
            let presets = preset_profiles
                .keys()
                .map(String::as_str)
                .chain(iter::once("random"))
                .sorted()
                .join(",");
            Err(anyhow::anyhow!(
                "PRESET should be comma-separated hex colors or one of {{{presets}}}"
            ))
        }
    }

    // Get preset
    let preset_string = options
        .preset
        .clone()
        .unwrap_or_else(|| config.preset.get_random_if_multiple());
    let color_profile = parse_preset_string(&preset_string, &config)?;
    debug!(?color_profile, "color profile");

    // Lighten
    let color_profile = if let Some(scale) = options.scale {
        color_profile.lighten(scale)
    } else if let Some(lightness) = options.lightness {
        color_profile.with_lightness(AssignLightness::Replace(lightness))
    } else {
        color_profile.with_lightness_adaptive(
            config
                .lightness_per_theme.map(|val| val.get(theme))
                .or(config.lightness)
                .unwrap_or_else(|| Config::default_lightness(theme)),
            theme,
        )
    };
    debug!(?color_profile, "lightened color profile");

    let asc = if let Some(asc) = cli_ascii {
        asc
    } else if let Some(path_str) = config.custom_ascii_path {
        let path = PathBuf::from(path_str);
        RawAsciiArt {
            asc: fs::read_to_string(&path)
                .with_context(|| format!("failed to read ascii from {path:?}"))?,
            fg: Vec::new(),
        }
    } else {
        get_distro_ascii(distro, backend).context("failed to get distro ascii")?
    };
    let asc = asc.to_normalized().context("failed to normalize ascii")?;
    let color_align = if options.random_alignment || config.color_align == ColorAlignment::Random {
        get_random_alignment(&color_profile, &asc)
    } else {
        config.color_align
    };
    let asc = asc
        .to_recolored(&color_align, &color_profile, color_mode, theme)
        .context("failed to recolor ascii")?;
    neofetch_util::run(asc, backend, args, palette)?;

    if options.ask_exit {
        input(Some("Press enter to exit...")).context("failed to read input")?;
    }

    Ok(())
}

/// Loads config from file.
///
/// Returns `None` if the config file does not exist.
#[tracing::instrument(level = "debug")]
fn load_config(path: &PathBuf) -> Result<Option<Config>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        },
        Err(err) => {
            return Err(err).with_context(|| format!("failed to open file {path:?} for reading"));
        },
    };

    let mut buf = String::new();

    file.read_to_string(&mut buf)
        .with_context(|| format!("failed to read from file {path:?}"))?;

    let deserializer = &mut serde_json::Deserializer::from_str(&buf);
    let config: Config = serde_path_to_error::deserialize(deserializer)
        .with_context(|| format!("failed to parse config from file {path:?}"))?;

    debug!(?config, "loaded config");

    Ok(Some(config))
}

fn det_bg() -> Result<Option<Srgb<u8>>, terminal_colorsaurus::Error> {
    if !io::stdout().is_terminal() {
        return Ok(None);
    }

    match background_color(QueryOptions::default()) {
        Ok(terminal_colorsaurus::Color { r, g, b, .. }) => {
            Ok(Some(Srgb::new(r, g, b).into_format()))
        }
        Err(err) => {
            debug!(?err, "failed to detect background color");
            Ok(None)
        }
    }
}

struct RawModeGuard {
    enabled: bool,
}

impl RawModeGuard {
    fn new() -> Result<Self> {
        Ok(Self { enabled: false })
    }

    fn enable(&mut self) -> Result<()> {
        if !self.enabled {
            enable_raw_mode().context("failed to enable terminal raw mode")?;
            self.enabled = true;
        }
        Ok(())
    }

    fn disable(&mut self) -> Result<()> {
        if self.enabled {
            disable_raw_mode().context("failed to disable terminal raw mode")?;
            self.enabled = false;
        }
        Ok(())
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.enabled {
            let _ = disable_raw_mode();
        }
    }
}

fn print_title_prompt(option_counter: NonZeroU8, prompt: &str) {
    printc!("&a{option_counter}. {prompt}");
}

fn parse_hex_colors(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|s| !s.is_empty())
        .filter_map(|tok| {
            let hex = tok.strip_prefix('#').unwrap_or(tok);
            if (hex.len() == 3 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                Some(format!("#{hex}"))
            } else {
                None
            }
        })
        .collect()
}

fn prompt_custom_flag(
    title: &str,
    option_counter: NonZeroU8,
    color_mode: AnsiMode,
    theme: TerminalTheme,
    default_lightness: Lightness,
    spacing: usize,
    debug_mode: bool,
) -> Result<String> {
    let mut input_text = String::new();
    let mut hint: Option<String> = None;
    let mut raw_mode = RawModeGuard::new().context("failed to initialize raw input mode")?;

    loop {
        raw_mode
            .disable()
            .context("failed to disable raw mode for rendering")?;

        clear_screen(Some(title), color_mode, debug_mode).context("failed to clear screen")?;
        print_title_prompt(option_counter, "Let's set up your custom flag!");
        println!(
            "Enter colors separated by spaces or commas (e.g. ff0000 00ff00 0000ff or #f00 #0f0):\n"
        );

        let colors = parse_hex_colors(&input_text);
        if !colors.is_empty() {
            if let Ok(profile) = build_hex_color_profile(&colors) {
                if let Ok(flag_preview) = profile
                    .with_lightness_adaptive(default_lightness, theme)
                    .color_text(
                        &" ".repeat(spacing),
                        color_mode,
                        ForegroundBackground::Background,
                        false,
                    )
                {
                    println!("Flag preview:");
                    printc(&flag_preview, color_mode)?;
                    printc(&flag_preview, color_mode)?;
                    printc(&flag_preview, color_mode)?;
                    let swatches = profile
                        .colors
                        .iter()
                        .zip(&colors)
                        .map(|(c_obj, c_str)| {
                            let ansi = c_obj.to_ansi_string(color_mode, ForegroundBackground::Foreground);
                            format!("{ansi}██\x1b[0m {c_str}")
                        })
                        .join("  ");
                    println!("Colors ({}): {swatches}\n", colors.len());
                }
            }
        } else {
            println!("Flag preview:");
            println!("(type hex colors to preview flag)\n\n\n");
        }

        println!("Press Enter to select this flag, or Esc to cancel.");
        if let Some(ref h) = hint {
            printc(&format!("&c{h}&r\n"), color_mode)?;
        }
        print!("> {input_text}");
        io::stdout().flush().context("failed to flush custom flag prompt")?;

        raw_mode
            .enable()
            .context("failed to enable raw mode for key input")?;

        let event = event::read().context("failed to read keyboard event")?;
        let Event::Key(key) = event else {
            continue;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }

        hint = None;

        match key.code {
            KeyCode::Enter => {
                let tokens: Vec<&str> = input_text
                    .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                    .filter(|s| !s.is_empty())
                    .collect();

                if tokens.is_empty() {
                    hint = Some("Please enter at least one valid hex color (e.g. ff0000).".to_string());
                } else {
                    let mut colors = Vec::new();
                    let mut invalid_tokens = Vec::new();
                    for tok in tokens {
                        let hex = tok.strip_prefix('#').unwrap_or(tok);
                        if (hex.len() == 3 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                            colors.push(format!("#{hex}"));
                        } else {
                            invalid_tokens.push(tok);
                        }
                    }

                    if !invalid_tokens.is_empty() {
                        hint = Some(format!(
                            "Invalid hex color(s): {}. Use 3 or 6 hex digits (e.g. ff0000 or #f00).",
                            invalid_tokens.join(", ")
                        ));
                    } else {
                        raw_mode
                            .disable()
                            .context("failed to disable raw mode after custom flag")?;
                        return Ok(colors.join(","));
                    }
                }
            }
            KeyCode::Backspace => {
                input_text.pop();
            }
            KeyCode::Esc => {
                raw_mode
                    .disable()
                    .context("failed to disable raw mode after custom flag cancel")?;
                return Ok(Preset::Rainbow.as_ref().to_owned());
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                raw_mode
                    .disable()
                    .context("failed to disable raw mode before interrupting")?;
                println!();
                return Err(anyhow::anyhow!("interrupted by user"));
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input_text.push(c);
            }
            _ => {}
        }
    }
}

/// Creates config interactively.
///
/// The config is automatically stored to file.
#[tracing::instrument(level = "debug")]
fn create_config(
    path: &PathBuf,
    distro: Option<&String>,
    backend: Backend,
    debug_mode: bool,
) -> Result<Config> {
    let det_bg = det_bg()?;
    debug!(?det_bg, "detected background color");
    let det_ansi = supports_color::on(supports_color::Stream::Stdout).map(|color_level| {
        #[allow(clippy::if_same_then_else)]
        if color_level.has_16m {
            AnsiMode::Rgb
        } else if color_level.has_256 {
            AnsiMode::Ansi256
        } else if color_level.has_basic {
            AnsiMode::Ansi256
        } else {
            unreachable!();
        }
    });
    debug!(?det_ansi, "detected color mode");

    // Try to get ascii from given backend first, if it fails, try neofetch backend
    let asc = get_distro_ascii(distro, backend).or_else(|_| get_distro_ascii(distro, Backend::Neofetch)).context("failed to get distro ascii from neofetch backend")?;
    let asc = asc.to_normalized().context("failed to normalize ascii")?;
    let theme = det_bg.map(|bg| bg.theme()).unwrap_or_default();
    let color_mode = det_ansi.unwrap_or(AnsiMode::Ansi256);
    let mut title = format!(
        "Welcome to {logo} Let's set up some colors first.",
        logo = color(
            match theme {
                TerminalTheme::Light => "&l&bhyfetch&~&L",
                TerminalTheme::Dark => "&l&bhy&ffetch&~&L",
            },
            color_mode,
        )
        .expect("logo should not contain invalid color codes")
    );
    clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;

    let mut option_counter = NonZeroU8::new(1).unwrap();

    fn update_title(title: &mut String, option_counter: &mut NonZeroU8, k: &str, v: &str) {
        let k: Cow<str> = if k.ends_with(':') {
            k.into()
        } else {
            format!("{k}:").into()
        };
        write!(title, "\n&e{option_counter}. {k:<30} &~{v}").unwrap();
        *option_counter = option_counter
            .checked_add(1)
            .expect("`option_counter` should not overflow `u8`");
    }

    //////////////////////////////
    // 0. Check term size

    {
        let (Width(term_w), Height(term_h)) = terminal_size().context("failed to get terminal size")?;
        let (term_w_min, term_h_min) = ((asc.w as u32 * 2 + 4).clamp(0, u16::MAX.into()) as u16, 30);
        if term_w < term_w_min || term_h < term_h_min {
            printc!("&cWarning: Your terminal is too small ({term_w} * {term_h}).\n\
                     Please resize it to at least ({term_w_min} * {term_h_min}) for better experience.");
            input(Some("Press enter to continue...")).context("failed to read input")?;
        }
    }

    //////////////////////////////
    // 1. Select color mode

    let default_color_profile = Preset::Rainbow.color_profile();

    let select_color_mode = || -> Result<(AnsiMode, &str)> {
        if det_ansi == Some(AnsiMode::Rgb) {
            return Ok((AnsiMode::Rgb, "Detected color mode"));
        }

        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;

        let (Width(term_w), _) = terminal_size().context("failed to get terminal size")?;

        let spline = BSpline::builder()
            .clamped()
            .elements(
                default_color_profile
                    .unique_colors()
                    .colors
                    .iter()
                    .map(|rgb_u8_color| rgb_u8_color.into_linear())
                    .collect::<Vec<_>>(),
            )
            .equidistant::<f32>()
            .degree(1)
            .normalized()
            .constant::<2>()
            .build()
            .expect("building spline should not fail");
        let [dmin, dmax] = spline.domain();
        let gradient: Vec<LinSrgb> = (0..term_w)
            .map(|i| spline.gen(remap(i as f32, 0.0, term_w as f32, dmin, dmax)))
            .collect();

        /// Maps `t` in range `[a, b)` to range `[c, d)`.
        fn remap(t: f32, a: f32, b: f32, c: f32, d: f32) -> f32 {
            (t - a) * ((d - c) / (b - a)) + c
        }

        let print_color_testing = |label: &str, mode: AnsiMode| {
            let label = format!("{label:^term_w$}", term_w = usize::from(term_w));
            let line = zip(gradient.iter(), label.chars()).fold(
                String::new(),
                |mut s, (&rgb_f32_color, t)| {
                    let rgb_u8_color = Srgb::<u8>::from_linear(rgb_f32_color);
                    let back = rgb_u8_color
                        .to_ansi_string(mode, ForegroundBackground::Background);
                    let fore = rgb_u8_color
                        .contrast_grayscale()
                        .to_ansi_string(AnsiMode::Ansi256, ForegroundBackground::Foreground);
                    write!(s, "{back}{fore}{t}").unwrap();
                    s
                },
            );
            printc!("{line}");
        };

        print_color_testing("8bit Color Testing", AnsiMode::Ansi256);
        print_color_testing("RGB Color Testing", AnsiMode::Rgb);

        println!();
        print_title_prompt(option_counter, "Which &bcolor system &ado you want to use?");
        println!("(If you can't see colors under \"RGB Color Testing\", please choose 8bit)\n");

        let choice = literal_input(
            "Your choice?",
            AnsiMode::VARIANTS,
            AnsiMode::Rgb.as_ref(),
            true,
            color_mode,
        )
        .context("failed to ask for choice input")?;
        Ok((
            choice.parse().expect("selected color mode should be valid"),
            "Selected color mode",
        ))
    };

    let color_mode = {
        let (color_mode, ttl) = select_color_mode().context("failed to select color mode")?;
        debug!(?color_mode, "selected color mode");
        update_title(&mut title, &mut option_counter, ttl, color_mode.as_ref());
        color_mode
    };

    //////////////////////////////
    // 2. Select theme (light/dark mode)

    let select_theme = || -> Result<(TerminalTheme, &str)> {
        if let Some(det_bg) = det_bg {
            return Ok((det_bg.theme(), "Detected background color"));
        }

        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;

        print_title_prompt(option_counter, "Is your terminal in &blight mode&~ or &4dark mode&~?");
        let choice = literal_input(
            "",
            TerminalTheme::VARIANTS,
            TerminalTheme::Dark.as_ref(),
            true,
            color_mode,
        )?;
        Ok((
            choice.parse().expect("selected theme should be valid"),
            "Selected background color",
        ))
    };

    let theme = {
        let (theme, ttl) = select_theme().context("failed to select theme")?;
        debug!(?theme, "selected theme");
        update_title(&mut title, &mut option_counter, ttl, theme.as_ref());
        theme
    };

    //////////////////////////////
    // 3. Choose preset

    // Create flag lines
    let mut flags = Vec::with_capacity(Preset::COUNT);
    let spacing = {
        let max_name_width = <Preset as VariantNames>::VARIANTS
            .iter()
            .map(|name| name.chars().count())
            .max()
            .expect("preset name iterator should not be empty");
        let max_color_width = <Preset as VariantArray>::VARIANTS
            .iter()
            .map(|preset| preset.color_profile().colors.len())
            .max()
            .expect("preset iterator should not be empty");
        let spacing = cmp::max(cmp::max(max_name_width, max_color_width), 20);
        let spacing: u8 = spacing.try_into().expect("`spacing` should fit in `u8`");
        cmp::max(spacing, 20)
    };
    for preset in <Preset as VariantArray>::VARIANTS {
        let color_profile = preset.color_profile();
        let flag = color_profile
            .color_text(
                " ".repeat(usize::from(spacing)),
                color_mode,
                ForegroundBackground::Background,
                false,
            )
            .with_context(|| format!("failed to color flag using preset: {preset:?}"))?;
        let name = format!(
            "{name:^spacing$}",
            name = preset.as_ref(),
            spacing = usize::from(spacing)
        );
        flags.push((
            preset.as_ref().to_owned(),
            [name, flag.clone(), flag.clone(), flag],
            preset.as_ref().to_ascii_lowercase(),
            color_profile,
        ));
    }

    let custom_profile = ColorProfile::from_hex_colors(vec![
        "#e06c75".to_string(),
        "#e5c07b".to_string(),
        "#98c379".to_string(),
        "#56b6c2".to_string(),
        "#61afef".to_string(),
        "#c678dd".to_string(),
    ]).expect("custom profile should be valid");
    let custom_flag = custom_profile
        .color_text(
            " ".repeat(usize::from(spacing)),
            color_mode,
            ForegroundBackground::Background,
            false,
        )
        .context("failed to color custom flag")?;
    let custom_name = format!(
        "{name:^spacing$}",
        name = "custom",
        spacing = usize::from(spacing)
    );
    flags.push((
        "custom".to_string(),
        [custom_name, custom_flag.clone(), custom_flag.clone(), custom_flag],
        "custom".to_string(),
        custom_profile,
    ));

    // Calculate flags per row
    let (flags_per_row, rows_per_page) = {
        let (Width(term_w), Height(term_h)) = terminal_size().context("failed to get term size")?;
        let flags_per_row = (term_w / (spacing as u16 + 2)).clamp(1, u8::MAX.into()) as u8;
        let rows_per_page = (term_h.saturating_sub(13) / 5).clamp(1, u8::MAX.into()) as u8;
        (flags_per_row, rows_per_page)
    };
    let flags_per_page = usize::from(flags_per_row) * usize::from(rows_per_page);

    fn filter_flag_indices(query: &str, flags: &[(String, [String; 4], String, ColorProfile)]) -> Vec<usize> {
        if query.is_empty() {
            return (0..flags.len()).collect();
        }

        let mut matched = flags
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, _, preset_name, _))| {
                let position = preset_name.find(query)?;
                Some((idx, preset_name.starts_with(query), position))
            })
            .collect::<Vec<_>>();

        // Prefix matches are shown first, then other substring matches ordered by earliest index.
        matched.sort_by_key(|&(idx, is_prefix, position)| (!is_prefix, position, idx));
        matched.into_iter().map(|(idx, _, _)| idx).collect()
    }

    fn print_flag_row(row: &[&[String; 4]], color_mode: AnsiMode) -> Result<()> {
        for i in 0..4 {
            let mut line = Vec::new();
            for flag in row {
                line.push(&*flag[i]);
            }
            printc(line.join("  "), color_mode).context("failed to print line")?;
        }
        println!();
        Ok(())
    }

    let default_lightness = Config::default_lightness(theme);
    let preset_default_colored = default_color_profile
        .with_lightness_adaptive(default_lightness, theme)
        .color_text(
            "preset",
            color_mode,
            ForegroundBackground::Foreground,
            false,
        )
        .expect("coloring text with default preset should not fail");

    let print_flag_page = |filtered_indices: &[usize],
                           page_num: usize,
                           filter: &str,
                           hint: Option<&str>|
     -> Result<()> {
        let num_pages = filtered_indices.len().div_ceil(flags_per_page).max(1);
        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
        print_title_prompt(option_counter, "Let's choose a flag!");
        println!(
            "Available flag presets:\nPage: {page} of {num_pages}\n",
            page = page_num + 1
        );

        let start = page_num * flags_per_page;
        let end = (start + flags_per_page).min(filtered_indices.len());
        let mut visible_rows: usize = 0;
        if start >= end {
            println!("No presets matched this filter.");
        } else {
            for row in filtered_indices[start..end].chunks(usize::from(flags_per_row)) {
                let row = row
                    .iter()
                    .map(|&idx| &flags[idx].1)
                    .collect::<Vec<&[String; 4]>>();
                print_flag_row(&row, color_mode).context("failed to print flag row")?;
                visible_rows += 1;
            }
            println!();
        }
        // Keep the prompt anchored by reserving a full page worth of flag rows.
        for _ in visible_rows..usize::from(rows_per_page) {
            for _ in 0..5 {
                println!();
            }
        }

        println!(
            "Use the up/down arrow keys to go to the previous/next page. Type to filter and press Enter to select."
        );
        printc(
            format!(
                "Which {preset_default_colored} do you want to use? (default: {}, comma-separated for multiple at random)",
                Preset::Rainbow.as_ref()
            ),
            color_mode,
        )
        .context("failed to print preset prompt")?;
        print!("> {filter}");
        io::stdout().flush().context("failed to flush preset prompt")?;

        if let Some(hint) = hint {
            println!("\n{hint}");
        }
        Ok(())
    };

    let selected_preset_names: Vec<String>;

    let mut page: usize = 0;
    let mut filter = String::new();
    let mut hint: Option<&str> = None;
    let mut raw_mode = RawModeGuard::new().context("failed to initialize raw input mode")?;
    loop {
        raw_mode
            .disable()
            .context("failed to disable raw mode for rendering")?;
        let filter_lower = filter.to_ascii_lowercase();
        let parts: Vec<&str> = filter_lower.split(',').collect();
        let current_query = parts.last().cloned().unwrap_or("");
        let filtered_indices = filter_flag_indices(current_query, &flags);
        let num_pages = filtered_indices.len().div_ceil(flags_per_page).max(1);
        page = page.min(num_pages - 1);

        print_flag_page(&filtered_indices, page, &filter, hint)
            .context("failed to print flag page")?;
        hint = None;

        raw_mode
            .enable()
            .context("failed to enable raw mode for key input")?;
        let event = event::read().context("failed to read keyboard event")?;
        let Event::Key(key) = event else {
            continue;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }

        match key.code {
            KeyCode::Enter => {
                let filter_lower = filter.to_ascii_lowercase();
                let parts: Vec<&str> = filter_lower.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                let mut resolved_presets = Vec::new();

                if parts.is_empty() {
                    // Default to Rainbow if nothing is entered
                    resolved_presets.push(Preset::Rainbow.as_ref().to_owned());
                } else if filter.contains('#') && !parts.iter().any(|p| flags.iter().any(|(name, _, lower, _)| name.eq_ignore_ascii_case(p) || lower == *p)) {
                    // Direct hex color input (e.g. "#ff0000, #00ff00" or "#ff0000 #00ff00")
                    let hex_colors = parse_hex_colors(&filter);
                    if !hex_colors.is_empty() {
                        resolved_presets.push(hex_colors.join(","));
                    } else {
                        hint = Some("One or more hex colors are invalid.");
                    }
                } else {
                    for part in parts.iter() {
                        if part.contains('#') {
                            let hex_colors = parse_hex_colors(part);
                            if !hex_colors.is_empty() {
                                resolved_presets.push(hex_colors.join(","));
                                continue;
                            }
                        }

                        let selection = flags
                            .iter()
                            .find(|(name, _, lower, _)| name.eq_ignore_ascii_case(part) || lower == *part)
                            .map(|(name, _, _, _)| name.clone())
                            .or_else(|| {
                                // Fuzzy match each part
                                let filtered = filter_flag_indices(part, &flags);
                                filtered.first().map(|&idx| flags[idx].0.clone())
                            });

                        if let Some(p) = selection {
                            resolved_presets.push(p);
                        } else {
                            hint = Some("One or more presets could not be found.");
                        }
                    }
                }

                if hint.is_none() {
                    selected_preset_names = resolved_presets;
                    break;
                }
            },
            KeyCode::Up => {
                page = (page + num_pages - 1) % num_pages;
            },
            KeyCode::Down => {
                page = (page + 1) % num_pages;
            },
            KeyCode::Backspace => {
                filter.pop();
                page = 0;
            },
            KeyCode::Esc => {
                filter.clear();
                page = 0;
            },
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                raw_mode
                    .disable()
                    .context("failed to disable raw mode before interrupting")?;
                println!();
                return Err(anyhow::anyhow!("interrupted by user"));
            },
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                filter.push(c);
                page = 0;
            },
            _ => {},
        }
    }
    raw_mode
        .disable()
        .context("failed to disable raw mode after preset selection")?;

    let mut resolved_custom_preset_names = Vec::new();
    for name in selected_preset_names {
        if name == "custom" {
            let custom_hex = prompt_custom_flag(
                &title,
                option_counter,
                color_mode,
                theme,
                default_lightness,
                usize::from(spacing),
                debug_mode,
            )?;
            resolved_custom_preset_names.push(custom_hex);
        } else {
            resolved_custom_preset_names.push(name);
        }
    }
    let selected_preset_names = resolved_custom_preset_names;

    let selected_presets = if selected_preset_names.len() > 1 {
        PresetValue::Multiple(selected_preset_names.clone())
    } else {
        PresetValue::Single(selected_preset_names.first().cloned().unwrap_or_else(|| Preset::Rainbow.as_ref().to_owned()))
    };

    let color_profile = {
        let first_name = selected_preset_names.first().cloned().unwrap_or_else(|| Preset::Rainbow.as_ref().to_owned());
        if first_name.contains('#') {
            let colors: Vec<String> = first_name.split(',').map(|s| s.trim().to_owned()).collect();
            build_hex_color_profile(&colors).expect("hex colors should be valid")
        } else {
            flags.iter().find(|(name, _, lower, _)| name == &first_name || lower.eq_ignore_ascii_case(&first_name)).map(|(_, _, _, p)| p.clone()).unwrap_or_else(|| Preset::Rainbow.color_profile())
        }
    };

    {
        let colored_names = selected_preset_names.iter().map(|name| {
            let profile = if name.contains('#') {
                let colors: Vec<String> = name.split(',').map(|s| s.trim().to_owned()).collect();
                build_hex_color_profile(&colors).expect("hex colors should be valid")
            } else {
                flags.iter().find(|(n, _, lower, _)| n == name || lower.eq_ignore_ascii_case(name)).map(|(_, _, _, p)| p.clone()).unwrap_or_else(|| Preset::Rainbow.color_profile())
            };
            profile.with_lightness_adaptive(default_lightness, theme)
                .color_text(name, color_mode, ForegroundBackground::Foreground, false)
                .expect("coloring text should not fail")
        }).join(", ");

        let label = if selected_preset_names.len() > 1 {
            "Selected flags (random)"
        } else {
            "Selected flag"
        };

        update_title(
            &mut title,
            &mut option_counter,
            label,
            &colored_names,
        );

        printc(
            format!(
                "Which {preset_default_colored} do you want to use? {}\n",
                colored_names
            ),
            color_mode,
        )
        .context("failed to print preset selection summary")?;
    }

    //////////////////////////////
    // 4. Dim/lighten colors

    let test_ascii = {
        let asc = &TEST_ASCII[1..TEST_ASCII.len().checked_sub(1).unwrap()];
        let asc = RawAsciiArt {
            asc: asc.to_owned(),
            fg: Vec::new(),
        };
        asc.to_normalized()
            .expect("normalizing test ascii should not fail")
    };

    let select_lightness = || -> Result<Lightness> {
        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
        print_title_prompt(option_counter, "Let's adjust the color brightness!");
        println!(
            "The colors might be a little bit too {bright_dark} for {light_dark} mode.\n",
            bright_dark = match theme {
                TerminalTheme::Light => "bright",
                TerminalTheme::Dark => "dark",
            },
            light_dark = theme.as_ref()
        );

        let color_align = ColorAlignment::Horizontal;

        // Print cats
        {
            let (Width(term_w), _) = terminal_size().context("failed to get terminal size")?;
            let num_cols = (term_w / (test_ascii.w as u16 + 2)).clamp(1, u8::MAX.into()) as u8;
            const MIN: f32 = 0.15;
            const MAX: f32 = 0.85;
            let ratios =
                (0..num_cols)
                    .map(|col| col as f32 / num_cols as f32)
                    .map(|r| match theme {
                        TerminalTheme::Light => r * (MAX - MIN) / 2.0 + MIN,
                        TerminalTheme::Dark => (r * (MAX - MIN) + (MAX + MIN)) / 2.0,
                    });
            let row: Vec<Vec<String>> = ratios
                .map(|r| {
                    let mut asc = test_ascii.clone();
                    asc.lines = asc
                        .lines
                        .join("\n")
                        .replace(
                            "{txt}",
                            &format!(
                                "{lightness:^5}",
                                lightness = format!("{lightness:.0}%", lightness = r * 100.0)
                            ),
                        )
                        .lines()
                        .map(ToOwned::to_owned)
                        .collect();
                    let asc = asc
                        .to_recolored(
                            &color_align,
                            &color_profile.with_lightness_adaptive(
                                Lightness::new(r)
                                    .expect("generated lightness should not be invalid"),
                                theme,
                            ),
                            color_mode,
                            theme,
                        )
                        .expect("recoloring test ascii should not fail");
                    asc.lines
                })
                .collect();
            for i in 0..usize::from(test_ascii.h) {
                let mut line = Vec::new();
                for lines in &row {
                    line.push(&*lines[i]);
                }
                printc(line.join("  "), color_mode).context("failed to print test ascii line")?;
            }
        }

        loop {
            println!("\nWhich brightness level looks the best? (Default: {default:.0}% for {light_dark} mode)",
                default = f32::from(default_lightness) * 100.0,
                light_dark = theme.as_ref()
            );
            let lightness = input(Some("> "))
                .context("failed to read input")?
                .trim()
                .to_lowercase();

            match parse_lightness(lightness, default_lightness) {
                Ok(lightness) => {
                    return Ok(lightness);
                },
                Err(err) => {
                    debug!(%err, "could not parse lightness");
                    printc!("&cUnable to parse lightness value, please enter a lightness value such as 45%, .45, or 45");
                },
            }
        }
    };

    fn parse_lightness(lightness: String, default: Lightness) -> Result<Lightness> {
        if lightness.is_empty() || ["unset", "none"].contains(&&*lightness) {
            return Ok(default);
        }

        let lightness = if let Some(lightness) = lightness.strip_suffix('%') {
            let lightness: RangedU8<0, 100> = lightness.parse()?;
            lightness.get() as f32 / 100.0
        } else {
            match lightness.parse::<RangedU8<0, 100>>() {
                Ok(lightness) => lightness.get() as f32 / 100.0,
                Err(_) => lightness.parse::<f32>()?,
            }
        };

        Ok(Lightness::new(lightness)?)
    }

    let lightness = select_lightness().context("failed to select lightness")?;
    debug!(?lightness, "selected lightness");
    let color_profile = color_profile.with_lightness_adaptive(lightness, theme);
    update_title(
        &mut title,
        &mut option_counter,
        "Selected brightness",
        &format!("{lightness:.2}", lightness = f32::from(lightness)),
    );

    //////////////////////////////
    // 5. Choose Default or Small Logo

    // Calculate amount of row/column that can be displayed on screen
    let (ascii_per_row, ascii_rows) = {
        let (Width(term_w), Height(term_h)) = terminal_size().context("failed to get terminal size")?;
        let ascii_per_row = (term_w / (asc.w as u16 + 4)).clamp(1, u8::MAX.into()) as u8;
        let ascii_rows = (term_h.saturating_sub(8) / (asc.h as u16 + 1)).clamp(1, u8::MAX.into()) as u8;
        (ascii_per_row, ascii_rows)
    };

    // get distro string and convert it into the enum, neofetch friendly format, so we can check for small and old logos with the {distro}_small / {distro}_old neofetch naming scheme.
    let tmp_dst = get_distro_name(backend).or_else(|_| get_distro_name(Backend::Neofetch)).context("failed to get distro name")?;
    let detected_dst = distro.map_or_else(
        || {
            Distro::detect(&tmp_dst)
                .map_or_else(|| tmp_dst.clone(), |d| format!("{:?}", d))
        },
        |d| d.to_string(),
    ).to_lowercase();

    let raw_dst = detected_dst.as_str();
    let base_distro = raw_dst
        .strip_suffix("_small")
        .or_else(|| raw_dst.strip_suffix("_old"))
        .unwrap_or(raw_dst);

    let detected_dst_old_fmt = format!("{base_distro}_old");
    let running_dst_old = if Distro::detect(&detected_dst_old_fmt).is_some() {
        detected_dst_old_fmt
    } else {
        "".to_string()
    };

    let detected_dst_small_fmt = format!("{base_distro}_small");
    let running_dst_sml = if Distro::detect(&detected_dst_small_fmt).is_some() {
        detected_dst_small_fmt
    } else {
        "".to_string()
    };

    // Load ascii for default, old, and small logos
    let default_asc = if raw_dst.ends_with("_old") || raw_dst.ends_with("_small") {
        get_distro_ascii(Some(base_distro), backend)
            .or_else(|_| get_distro_ascii(Some(base_distro), Backend::Neofetch))
            .ok()
            .and_then(|a| a.to_normalized().ok())
            .unwrap_or_else(|| asc.clone())
    } else {
        asc.clone()
    };

    let old_asc = if !running_dst_old.is_empty() {
        get_distro_ascii(Some(&running_dst_old), backend)
            .or_else(|_| get_distro_ascii(Some(&running_dst_old), Backend::Neofetch))
            .ok()
            .and_then(|a| a.to_normalized().ok())
    } else {
        None
    };

    let small_asc = if !running_dst_sml.is_empty() {
        get_distro_ascii(Some(&running_dst_sml), backend)
            .or_else(|_| get_distro_ascii(Some(&running_dst_sml), Backend::Neofetch))
            .ok()
            .and_then(|a| a.to_normalized().ok())
    } else {
        None
    };

    let mut asc = asc;
    let mut logo_chosen: Option<String> = distro.cloned();

    let mut ds_arrangements: Vec<(&str, NormalizedAsciiArt)> = vec![
        ("Default", default_asc.clone()),
    ];

    if let Some(ref o) = old_asc {
        if o.lines != default_asc.lines {
            ds_arrangements.push(("Old", o.clone()));
        }
    }

    if let Some(ref s) = small_asc {
        if s.lines != default_asc.lines {
            ds_arrangements.push(("Small", s.clone()));
        }
    }

    if ds_arrangements.len() > 1 {
        let arrangements: IndexMap<Cow<str>, NormalizedAsciiArt> =
            ds_arrangements.into_iter().map(|(k, a)| (k.into(), a)).collect();

        let has_old = arrangements.contains_key("Old");
        let has_small = arrangements.contains_key("Small");

        let max_h = arrangements.values().map(|a| usize::from(a.h)).max().unwrap_or(usize::from(asc.h));
        let max_w = arrangements.values().map(|a| usize::from(a.w)).max().unwrap_or(usize::from(asc.w));

        {
            clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;

            let (Width(term_w), _) = terminal_size().unwrap_or((Width(80), Height(24)));
            let ascii_per_row = (term_w / (max_w as u16 + 6)).clamp(1, u8::MAX.into()) as u8;

            let asciis: Vec<Vec<String>> = arrangements
                .iter()
                .map(|(k, a)| {
                    let mut v: Vec<String> = a
                        .to_recolored(&ColorAlignment::Horizontal, &color_profile, color_mode, theme)
                        .context("failed to recolor ascii")?
                        .lines;

                    let pad_len = max_h.saturating_sub(v.len()) / 2;
                    let empty_line = " ".repeat(usize::from(a.w));
                    let pad_v: Vec<String> = vec![empty_line.clone(); pad_len];
                    v.splice(0..0, pad_v);

                    let pad_diff = max_h.saturating_sub(v.len());
                    v.extend(std::iter::repeat(empty_line).take(pad_diff));
                    v.push(format!("{k:^asc_width$}", asc_width = usize::from(a.w)));
                    Ok(v)
                })
                .collect::<Result<_>>()?;

            for row in &asciis.into_iter().chunks(usize::from(ascii_per_row)) {
                let row: Vec<Vec<String>> = row.collect();

                for i in 0..=max_h {
                    let mut line = Vec::new();
                    for lines in &row {
                        line.push(&*lines[i]);
                    }
                    printc(line.join("        "), color_mode).context("failed to print ascii line")?;
                }

                println!();
            }

            let prompt_text = match (has_old, has_small) {
                (true, true) => "Do you want the default logo, the old logo, or the small logo?",
                (true, false) => "Do you want the default logo, or the old logo?",
                (false, true) => "Do you want the default logo, or the small logo?",
                (false, false) => unreachable!(),
            };

            print_title_prompt(option_counter, prompt_text);

            let mut opts: Vec<Cow<str>> = vec!["default".into()];
            if has_old {
                opts.push("old".into());
            }
            if has_small {
                opts.push("small".into());
            }

            let choice = literal_input("Your choice?", &opts[..], "default", true, color_mode)
                .context("failed to ask for choice input")
                .context("failed to select logo type")?;

            match choice.to_lowercase().as_str() {
                "old" => {
                    logo_chosen = Some(running_dst_old);
                    if let Some(o) = old_asc {
                        asc = o;
                    }
                }
                "small" => {
                    logo_chosen = Some(running_dst_sml);
                    if let Some(s) = small_asc {
                        asc = s;
                    }
                }
                _ => {
                    logo_chosen = distro.map(|_| base_distro.to_string());
                    asc = default_asc;
                }
            }

            update_title(
                &mut title,
                &mut option_counter,
                "Selected logo type",
                choice.as_ref(),
            );
        }
    }

    //////////////////////////////
    // 6. Color arrangement

    let color_align: ColorAlignment;

    // Displays horizontal and vertical arrangements in the first iteration, but
    // hide them in later iterations
    let hv_arrangements = [
        ("Horizontal", ColorAlignment::Horizontal),
        ("Vertical", ColorAlignment::Vertical),
    ];
    let mut arrangements: IndexMap<Cow<str>, ColorAlignment> =
        hv_arrangements.map(|(k, ca)| (k.into(), ca)).into();

    let slots: IndexSet<NeofetchAsciiIndexedColor> = {
        let asc = asc.lines.join("\n");
        let ac =
            NEOFETCH_COLORS_AC.get_or_init(|| AhoCorasick::new(NEOFETCH_COLOR_PATTERNS).unwrap());
        let mut v: Vec<NeofetchAsciiIndexedColor> = ac.find_iter(&asc)
            .map(|m| {
                let ai_start = m.start().checked_add(3).unwrap();
                let ai_end = m.end().checked_sub(1).unwrap();
                asc[ai_start..ai_end]
                    .parse()
                    .expect("neofetch ascii color index should not be invalid")
            })
            .collect();
        v.sort();
        v.into_iter().collect()
    };

    // Loop for random rolling
    let mut rng = fastrand::Rng::new();
    let mut is_first = true;
    loop {
        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;

        // Random color schemes
        let mut preset_indices: Vec<PresetIndexedColor> = (0..color_profile.unique_colors().colors.len()).map(|x| (x as u8).into()).collect();
        while preset_indices.len() < slots.len() {
            preset_indices.extend_from_within(0..);
        }
        let ordered_p: Vec<PresetIndexedColor> = preset_indices[..slots.len()].to_vec();
        let preset_index_permutations: IndexSet<Vec<PresetIndexedColor>> = preset_indices
            .into_iter()
            .permutations(slots.len())
            .take(1000)
            .collect();
        let random_count = (ascii_per_row as usize * ascii_rows as usize).saturating_sub(arrangements.len()).clamp(0, u8::MAX.into()) as u8;

        let is_sequential = is_first && color_profile.unique_colors().colors.len() == slots.len();
        let choices: IndexSet<Vec<PresetIndexedColor>> = if random_count == 0 {
            IndexSet::new()
        } else if is_sequential {
            let other_permutations: IndexSet<Vec<PresetIndexedColor>> = preset_index_permutations
                .into_iter()
                .filter(|p| p != &ordered_p)
                .collect();
            let mut choices: IndexSet<Vec<PresetIndexedColor>> = IndexSet::new();
            choices.insert(ordered_p);
            let sample_count = usize::from(random_count) - 1;
            if sample_count >= other_permutations.len() {
                choices.extend(other_permutations);
            } else {
                choices.extend(rng.choose_multiple(other_permutations.into_iter(), sample_count));
            }
            choices
        } else {
            if usize::from(random_count) >= preset_index_permutations.len() {
                preset_index_permutations
            } else {
                rng.choose_multiple(
                    preset_index_permutations.into_iter(),
                    usize::from(random_count),
                )
                .into_iter()
                .collect()
            }
        };
        let choices: Vec<IndexMap<NeofetchAsciiIndexedColor, PresetIndexedColor>> = choices
            .into_iter()
            .map(|c| {
                c.into_iter()
                    .enumerate()
                    .map(|(ai, pi)| (slots[ai], pi))
                    .collect()
            })
            .collect();
        arrangements.extend(choices.into_iter().enumerate().map(|(i, colors)| {
            (format!("random{i}").into(), ColorAlignment::Custom {
                colors,
            })
        }));
        let asciis: Vec<Vec<String>> = arrangements
            .iter()
            .map(|(k, ca)| {
                let mut v: Vec<String> = asc
                    .to_recolored(ca, &color_profile, color_mode, theme)
                    .context("failed to recolor ascii")?
                    .lines;
                v.push(format!("{k:^asc_width$}", asc_width = usize::from(asc.w)));
                Ok(v)
            })
            .collect::<Result<_>>()?;

        for row in &asciis.into_iter().chunks(usize::from(ascii_per_row)) {
            let row: Vec<Vec<String>> = row.collect();

            // Print by row
            for i in 0..usize::from(asc.h).checked_add(1).unwrap() {
                let mut line = Vec::new();
                for lines in &row {
                    line.push(&*lines[i]);
                }
                printc(line.join("    "), color_mode).context("failed to print ascii line")?;
            }
            println!();
        }

        print_title_prompt(option_counter, "Let's choose a color arrangement!");
        println!("You can choose standard horizontal or vertical alignment, or use one of the random color schemes. You can type \"roll\" to randomize again. Additionally, 'truerandom' will generate a fresh random color scheme every time hyfetch runs.\n");
        let mut opts: Vec<Cow<str>> = ["horizontal", "vertical", "roll", "truerandom"].map(Into::into).into();
        opts.extend((0..random_count).map(|i| format!("random{i}").into()));
        let choice = literal_input("Your choice?", &opts[..], "horizontal", true, color_mode)
            .context("failed to ask for choice input")
            .context("failed to select color alignment")?;

        if choice == "roll" {
            arrangements.clear();
            is_first = false;
            continue;
        }

        // Save choice
        color_align = if choice == "horizontal" { ColorAlignment::Horizontal }
        else if choice == "vertical" { ColorAlignment::Vertical }
        else if choice == "truerandom" { ColorAlignment::Random }
        else {
            arrangements.into_iter()
                .find_map(|(k, ca)| {
                    if k.to_lowercase() == choice {
                        Some(ca)
                    } else {
                        None
                    }
                })
                .expect("selected color alignment is not valid") // TODO: it sould ask the user to retry instead of panicking
        };
        debug!(?color_align, "selected color alignment");
        break;
    }

    update_title(
        &mut title,
        &mut option_counter,
        "Selected color alignment",
        color_align.as_ref(),
    );

    //////////////////////////////
    // 7. Select *fetch backend

    let select_backend = || -> Result<Backend> {
        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
        print_title_prompt(option_counter, "Select a *fetch backend");

        // Check if fastfetch is installed
        let fastfetch_path = fastfetch_path().ok();

        // Check if macchina is installed
        #[cfg(feature = "macchina")]
        let macchina_path = macchina_path().unwrap_or(None);

        printc!("- &bneofetch&r: Written in bash, &nbest compatibility&r on Unix systems");
        printc!("- &bfastfetch&r: Written in C, &nbest performance&r {}",
            fastfetch_path
            .map(|path| format!("&a(Installed at {path})", path = path.display()))
            .unwrap_or_else(|| "&c(Not installed)".to_owned())
        );
        #[cfg(feature = "macchina")]
        printc!("- &bmacchina&r: Written in Rust, &nbest performance&r {}\n",
            macchina_path
            .map(|path| format!("&a(Installed at {path})", path = path.display()))
            .unwrap_or_else(|| "&c(Not installed)".to_owned())
        );

        let choice = literal_input(
            "Your choice?",
            Backend::VARIANTS,
            backend.as_ref(),
            true,
            color_mode,
        )
        .context("failed to ask for choice input")?;
        Ok(choice.parse().expect("selected backend should be valid"))
    };

    let backend = select_backend().context("failed to select backend")?;
    update_title(
        &mut title,
        &mut option_counter,
        "Selected backend",
        backend.as_ref(),
    );

    //////////////////////////////
    // 7.5. Prepare macchina advanced options

    #[cfg(feature = "macchina")]
    let mut palette: Option<Palette> = None;

    //////////////////////////////
    // 8. Custom ASCII file
    let mut custom_ascii_path: Option<String> = None;
    clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
    let choice = literal_input(
        "Do you want to specify a custom ASCII file?",
        &["y", "n"],
        "n",
        true,
        color_mode,
    )
    .context("failed to ask for choice input")?;

    if choice == "y" {
        loop {
            let pth = input(Some("Path to custom ASCII file (must be UTF-8 encoded, empty to skip): "))?.trim().to_owned();
            if pth.is_empty() {
                printc!("&cNo path entered. Skipping custom ASCII file.");
                break;
            }

            let pth_buf = PathBuf::from(&pth);
            if !pth_buf.is_file() {
                printc!("&cError: File not found at {pth}");
                continue;
            }

            match fs::read_to_string(&pth_buf) {
                Ok(_) => {
                    custom_ascii_path = Some(pth);
                    update_title(
                        &mut title,
                        &mut option_counter,
                        "Custom ASCII file",
                        custom_ascii_path.as_ref().unwrap(),
                    );
                    break;
                }
                Err(e) => {
                    printc!("&cError: File is not UTF-8 encoded or an unexpected error occurred: {e}");
                    continue;
                }
            }
        }
    }

    //////////////////////////////
    // 9. Macchina advanced options

    #[cfg(feature = "macchina")]
    if backend == Backend::Macchina {
        clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
        print_title_prompt(option_counter, "Edit advanced options for macchina?");
        let choice = literal_input("Your choice?", &["y", "n"], "n", true, color_mode)
            .context("failed to ask for macchina advanced options input")?;

        if choice == "y" {
            use hyfetch::formatc;

            palette = Some(Palette::Full("".to_owned()));
            let mut current_title = "Create a glyph for macchina (leave empty for None):";

            clear_screen(Some(&title), color_mode, debug_mode)
                    .context("failed to clear screen")?;
            print_title_prompt(option_counter, current_title);

            const DARK_COLORS: [&str; 8] = ["&0","&4","&2","&6","&1","&5","&3","&8"];
            const LIGHT_COLORS: [&str; 8] = ["&8","&c","&a","&e","&9","&d","&b","&f"];

            let to_palette = |glyph: &str, colors: [&str; 8]| -> String {
                colors
                    .into_iter()
                    .map(|s| s.to_owned() + glyph + "&r" )
                    .collect()
            };

            let print_palette = |palette: &mut Palette, current_title: &str| -> Result<()> {
                clear_screen(Some(&title), color_mode, debug_mode)
                    .context("failed to clear screen")?;
                print_title_prompt(option_counter, current_title);
                println!("Useful characters: █▓▒░▄‗");

                match palette {
                    Palette::Full(glyph) =>
                        printc!("Preview:\n{}\n{}\n", to_palette(glyph, DARK_COLORS),
                                                    to_palette(glyph, LIGHT_COLORS)),
                    Palette::Light(glyph) =>
                        printc!("Preview:\n{}\n\n", to_palette(glyph, LIGHT_COLORS)),
                    Palette::Dark(glyph) =>
                        printc!("Preview:\n{}\n\n", to_palette(glyph, DARK_COLORS))
                }
                print!("> {}", palette.get_glyph());
                io::stdout().flush().context("failed to flush preset prompt")?;
                Ok(())
            };

            let mut raw_mode = RawModeGuard::new().context("failed to initialize raw input mode")?;
            loop {
                raw_mode
                    .disable()
                    .context("failed to disable raw mode for rendering")?;

                print_palette(palette.as_mut().unwrap(), current_title).context("failed to print palette during glyph input")?;

                raw_mode
                    .enable()
                    .context("failed to enable raw mode for key input")?;
                let event = event::read().context("failed to read keyboard event")?;
                let Event::Key(key) = event else {
                    continue;
                };
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }

                match key.code {
                    KeyCode::Enter => {
                        break;
                    },
                    KeyCode::Backspace => {
                        palette.as_mut().unwrap().get_glyph_mut().pop();
                    },
                    KeyCode::Esc => {
                        palette.as_mut().unwrap().get_glyph_mut().clear();
                    },
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        raw_mode
                            .disable()
                            .context("failed to disable raw mode before interrupting")?;
                        println!();
                        return Err(anyhow::anyhow!("interrupted by user"));
                    },
                    KeyCode::Char(c)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        palette.as_mut().unwrap().get_glyph_mut().push(c);
                    },
                    _ => {},
                }
            }
            raw_mode
                .disable()
                .context("failed to disable raw mode after entering glyph")?;
            drop(raw_mode);

            if palette.as_ref().unwrap().get_glyph().is_empty() {
                palette = None;
            }

            if let Some(palette) = palette.as_mut() {
                current_title = "Pick your palette type!";

                let mut raw_mode = RawModeGuard::new().context("failed to initialize raw input mode")?;
                let mut select_display: String;
                loop {
                    raw_mode
                        .disable()
                        .context("failed to disable raw mode for rendering")?;

                    print_palette(palette, current_title).context("failed to clear screen during glyph input")?;
                    select_display = match palette {
                        Palette::Full(_) => formatc!("&l&o&nFull&r, Light, Dark"),
                        Palette::Light(_) => formatc!("Full, &l&o&nLight&r, Dark"),
                        Palette::Dark(_) => formatc!("Full, Light, &l&o&nDark")
                    };
                    println!("\n> {}", select_display);

                    raw_mode
                        .enable()
                        .context("failed to enable raw mode for key input")?;
                    let event = event::read().context("failed to read keyboard event")?;
                    let Event::Key(key) = event else {
                        continue;
                    };
                    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                        continue;
                    }
                    match key.code {
                        KeyCode::Enter => break,
                        KeyCode::Left => palette.shift_type(false),
                        KeyCode::Right => palette.shift_type(true),
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            raw_mode
                                .disable()
                                .context("failed to disable raw mode before interrupting")?;
                            println!();
                            return Err(anyhow::anyhow!("interrupted by user"));
                        },
                        _ => {}
                    }
                }
            };

            let preview = match palette.as_ref() {
                Some(p) => match p {
                    Palette::Full(glyph) =>
                        formatc!("\n{}\n{}", to_palette(glyph, DARK_COLORS),
                                              to_palette(glyph, LIGHT_COLORS)),
                    Palette::Light(glyph) =>
                        formatc!("\n{}", to_palette(glyph, LIGHT_COLORS)),
                    Palette::Dark(glyph) =>
                        formatc!("\n{}", to_palette(glyph, DARK_COLORS))
                },
                None => "None".to_owned()
            };

            update_title(
                &mut title,
                &mut option_counter,
                "Customized palette",
                &preview
            );
        }
    }

    #[cfg(feature = "macchina")]
    let palette_glyph: Option<String> = palette.as_ref().map(|palette| palette.get_glyph().to_owned());
    #[cfg(feature = "macchina")]
    let palette_type: Option<String> = palette.as_ref().map(ToString::to_string);

    // Create config
    clear_screen(Some(&title), color_mode, debug_mode).context("failed to clear screen")?;
    let config = Config {
        preset: selected_presets,
        mode: color_mode,
        light_dark: Some(theme),
        auto_detect_light_dark: Some(det_bg.is_some()),
        lightness: Some(lightness),
        lightness_per_theme: None,
        color_align,
        backend,
        args: None,
        distro: logo_chosen,
        pride_month_disable: false,
        custom_ascii_path,
        custom_presets: None,
        #[cfg(feature = "macchina")]
        palette_glyph,
        #[cfg(feature = "macchina")]
        palette_type,
    };
    debug!(?config, "created config");

    // Save config
    let save = literal_input("Save config?", &["y", "n"], "y", true, color_mode)
        .context("failed to ask for choice input")?;
    if save == "y" {
        match path.parent().context("invalid config file path")? {
            parent_path if parent_path != Path::new("") => {
                fs::create_dir_all(parent_path)
                    .with_context(|| format!("failed to create dir {parent_path:?}"))?;
            },
            _ => {
                // Nothing to do if it's a relative path with one component
            },
        }
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("failed to open file {path:?} for writing"))?;
        let mut serializer =
            serde_json::Serializer::with_formatter(file, PrettyFormatter::with_indent(b"    "));
        config
            .serialize(&mut serializer)
            .with_context(|| format!("failed to write config to file {path:?}"))?;
        debug!(?path, "saved config");
    }

    Ok(config)
}

fn init_tracing_subsriber(debug_mode: bool) -> Result<()> {
    use std::env;
    use std::str::FromStr as _;

    use tracing::Level;
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::fmt::Subscriber;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let builder = Subscriber::builder();

    // Remove the default max level filter from the subscriber; it will be added to
    // the `Targets` filter instead if no filter is set in `RUST_LOG`.
    // Replacing the default `LevelFilter` with an `EnvFilter` would imply this,
    // but we can't replace the builder's filter with a `Targets` filter yet.
    let builder = builder.with_max_level(LevelFilter::TRACE);

    let subscriber = builder.finish();
    let subscriber = {
        let targets = match env::var("RUST_LOG") {
            Ok(var) => Targets::from_str(&var)
                .map_err(|e| {
                    eprintln!("Ignoring `RUST_LOG={var:?}`: {e}");
                })
                .unwrap_or_default(),
            Err(env::VarError::NotPresent) => {
                Targets::new().with_default(Subscriber::DEFAULT_MAX_LEVEL)
            },
            Err(e) => {
                eprintln!("Ignoring `RUST_LOG`: {e}");
                Targets::new().with_default(Subscriber::DEFAULT_MAX_LEVEL)
            },
        };
        let targets = if debug_mode {
            targets.with_target(env!("CARGO_CRATE_NAME"), Level::DEBUG)
        } else {
            targets
        };
        subscriber.with(targets)
    };

    subscriber
        .try_init()
        .context("failed to set the global default subscriber")
}
