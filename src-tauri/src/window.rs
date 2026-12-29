use tauri::{
    AppHandle, Manager, Theme, WebviewWindow, WebviewWindowBuilder, webview::PageLoadEvent,
    window::Color,
};

use crate::domain::AppSettings;

/// `--background` of each theme in `src/styles/global.css`.
const DARK: Color = Color(0x0a, 0x0a, 0x0a, 0xff);
const LIGHT: Color = Color(0xfc, 0xfc, 0xfc, 0xff);

/// Opens the main window in the saved theme. It stays hidden until the page has
/// loaded, so neither an empty window nor the other theme shows first.
pub fn open(app: &AppHandle, settings: &AppSettings) -> tauri::Result<()> {
    let config = app
        .config()
        .app
        .windows
        .first()
        .cloned()
        .unwrap_or_default();
    let window = WebviewWindowBuilder::from_config(app, &config)?
        .visible(false)
        .initialization_script(appearance_script(settings))
        .on_page_load(|window, page| {
            if page.event() == PageLoadEvent::Finished {
                let _ = window.show();
            }
        })
        .build()?;
    paint(&window, &settings.theme);
    Ok(())
}

/// Matches the window behind the page to a theme that was just saved.
pub fn repaint(app: &AppHandle, theme: &str) {
    if let Some(window) = app.get_webview_window("main") {
        paint(&window, theme);
    }
}

fn paint(window: &WebviewWindow, theme: &str) {
    let color = background(theme, || window.theme().unwrap_or(Theme::Dark));
    let _ = window.set_background_color(Some(color));
}

fn background(theme: &str, system: impl FnOnce() -> Theme) -> Color {
    match theme {
        "dark" => DARK,
        "light" => LIGHT,
        _ if system() == Theme::Light => LIGHT,
        _ => DARK,
    }
}

/// Styles the page before its first paint. Some web views run this before the
/// `<html>` element exists.
fn appearance_script(settings: &AppSettings) -> String {
    let theme = serde_json::json!(settings.theme);
    let accent = serde_json::json!(settings.accent);
    let reduced_motion = settings.reduced_motion;
    format!(
        "(() => {{
  const apply = () => {{
    const root = document.documentElement;
    if (!root) return false;
    root.dataset.theme = {theme};
    root.dataset.accent = {accent};
    root.classList.toggle('reduce-motion', {reduced_motion});
    return true;
  }};
  if (!apply())
    new MutationObserver((_, observer) => apply() && observer.disconnect())
      .observe(document, {{ childList: true }});
}})();"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_waits_for_the_saved_theme() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        // Tauri would otherwise open it before the settings are read.
        assert_eq!(config["app"]["windows"][0]["create"], false);
    }

    #[test]
    fn the_page_gets_the_saved_appearance_before_it_loads() {
        let settings = AppSettings {
            theme: "dark".into(),
            accent: "pink".into(),
            reduced_motion: true,
            ..AppSettings::default()
        };
        let script = appearance_script(&settings);
        for line in [
            "root.dataset.theme = \"dark\";",
            "root.dataset.accent = \"pink\";",
            "root.classList.toggle('reduce-motion', true);",
        ] {
            assert!(script.contains(line), "{script}");
        }
    }

    #[test]
    fn a_saved_theme_wins_over_the_system_theme() {
        assert_eq!(background("dark", || Theme::Light), DARK);
        assert_eq!(background("light", || Theme::Dark), LIGHT);
        assert_eq!(background("system", || Theme::Light), LIGHT);
        assert_eq!(background("system", || Theme::Dark), DARK);
    }

    #[test]
    fn the_window_color_matches_the_stylesheet() {
        let styles = include_str!("../../src/styles/global.css");
        for (theme, Color(red, green, blue, _)) in
            [(":root {", DARK), (":root[data-theme=\"light\"] {", LIGHT)]
        {
            let block = styles
                .split_once(theme)
                .unwrap()
                .1
                .split_once('}')
                .unwrap()
                .0;
            assert!(block.contains(&format!("--background: #{red:02x}{green:02x}{blue:02x};")));
        }
    }
}
