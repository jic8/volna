use std::path::PathBuf;

use gtk::{
    gdk,
    gdk_pixbuf,
    gio::{self, prelude::SettingsExt},
    glib,
};

/// Цвет, подобранный по файлу обоев.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Оттенок, который выбран как акцент, и его насыщенность и яркость.
const HUE_BINS: usize = 24;
/// Серый и почти чёрный не годится в акцент: он неотличим от фона и текста.
const MIN_SATURATION: f32 = 0.18;
const MIN_VALUE: f32 = 0.18;
/// Границы, в которых акцент остаётся различимым и на светлом, и на тёмном фоне.
const SATURATION_RANGE: (f32, f32) = (0.40, 0.80);
const VALUE_RANGE: (f32, f32) = (0.55, 0.85);

/// Заставляет плеер искать обои и краситься в их цвет. Ищем вне потока
/// интерфейса: файл обоев — это картинка в несколько мегабайт.
pub fn start() {
    let (tx, rx) = async_channel::unbounded::<Rgb>();

    std::thread::spawn(move || {
        let Some(path) = wallpaper_file() else { return };
        let Ok(pixbuf) = gdk_pixbuf::Pixbuf::from_file_at_size(&path, 96, 96) else { return };
        if let Some(color) = pick_accent(&pixels_of(&pixbuf)) {
            let _ = tx.try_send(color);
        }
    });

    glib::spawn_future_local(async move {
        if let Ok(color) = rx.recv().await {
            apply(color);
        }
    });
}

/// Кладёт цвет в CSS-переменную, из которой плеер красит волну, название и
/// отметку текущего трека. Без этой переменной те же правила берут акцент темы.
fn apply(color: Rgb) {
    let Some(display) = gdk::Display::default() else { return };
    let css = gtk::CssProvider::new();
    css.load_from_string(&format!(
        "window {{ --volna-accent: #{:02x}{:02x}{:02x}; }}",
        color.r, color.g, color.b
    ));
    gtk::style_context_add_provider_for_display(
        &display,
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );
}

/// Ищет файл обоев. У рабочего стола нет стандарта на «отдай мои обои»: портал
/// умеет их только ставить. Поэтому перебираем известные места — KDE и GNOME.
fn wallpaper_file() -> Option<PathBuf> {
    let config = glib::user_config_dir();
    for name in ["plasma-org.kde.plasma.desktop-appletsrc", "plasmarc"] {
        let Ok(text) = std::fs::read_to_string(config.join(name)) else {
            continue;
        };
        if let Some(path) = plasma_wallpapers(&text).into_iter().find(|path| path.is_file()) {
            return Some(path);
        }
    }
    gnome_wallpaper().filter(|path| path.is_file())
}

/// Ключи обоев из конфигов KDE: `Image` и `url` в секциях `[..][Wallpaper][..]`
/// конфига апплетов и `pre1File`/`pre2File` в `plasmarc`.
fn plasma_wallpapers(text: &str) -> Vec<PathBuf> {
    const KEYS: [&str; 4] = ["Image=", "url=", "pre1File=", "pre2File="];
    let mut found = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim_end();
        if line.starts_with('[') {
            inside = line.contains("[Wallpaper]");
            continue;
        }
        if !inside {
            continue;
        }
        for key in KEYS {
            if let Some(path) = line.trim().strip_prefix(key).and_then(path_of) {
                found.push(path);
            }
        }
    }
    found
}

fn gnome_wallpaper() -> Option<PathBuf> {
    let source = gio::SettingsSchemaSource::default()?;
    source.lookup("org.gnome.desktop.background", true)?;
    let settings = gio::Settings::new("org.gnome.desktop.background");
    path_of(&settings.string("picture-uri-dark"))
}

/// Превращает `file:///путь` или просто путь в путь; относительные и
/// не-файловые адреса нам не нужны.
fn path_of(value: &str) -> Option<PathBuf> {
    let value = value.trim().trim_matches('"');
    let value = value.strip_prefix("file://").unwrap_or(value);
    if value.starts_with('/') {
        Some(PathBuf::from(value))
    } else {
        None
    }
}

/// Пиксели изображения списком цветов; альфа-канал для обоев не важен.
fn pixels_of(pixbuf: &gdk_pixbuf::Pixbuf) -> Vec<Rgb> {
    let (width, height) = (pixbuf.width() as usize, pixbuf.height() as usize);
    let (rowstride, channels) = (pixbuf.rowstride() as usize, pixbuf.n_channels() as usize);
    // SAFETY: пикбафер принадлежит этому потоку, других ссылок на его
    // данные нет, и дальше мы только читаем.
    let data = unsafe { pixbuf.pixels() };
    let mut colors = Vec::with_capacity(width * height);
    for row in 0..height {
        for column in 0..width {
            let at = row * rowstride + column * channels;
            if at + 2 >= data.len() {
                break;
            }
            colors.push(Rgb {
                r: data[at],
                g: data[at + 1],
                b: data[at + 2],
            });
        }
    }
    colors
}

/// Самый частый цветной оттенок из пикселей. Оттенки группируются, серый и
/// чёрный отбрасываются, а насыщенность и яркость подтягиваются к диапазону,
/// в котором цвет читаем на фоне окна любого цвета.
pub fn pick_accent(colors: &[Rgb]) -> Option<Rgb> {
    let mut count = [0f32; HUE_BINS];
    let mut hue_sin = [0f32; HUE_BINS];
    let mut hue_cos = [0f32; HUE_BINS];
    let mut saturation = [0f32; HUE_BINS];
    let mut value = [0f32; HUE_BINS];

    for color in colors {
        let (h, s, v) = hsv(*color);
        if s < MIN_SATURATION || v < MIN_VALUE {
            continue;
        }
        let bin = (h / 360.0 * HUE_BINS as f32) as usize % HUE_BINS;
        // среднее берём по кругу: оттенки 355 и 5 — это один красный, а не
        // противоположности
        let radians = h.to_radians();
        count[bin] += 1.0;
        hue_sin[bin] += radians.sin();
        hue_cos[bin] += radians.cos();
        saturation[bin] += s;
        value[bin] += v;
    }

    let best = (0..HUE_BINS).max_by(|a, b| {
        count[*a]
            .partial_cmp(&count[*b])
            .unwrap_or(std::cmp::Ordering::Equal)
    })?;
    if count[best] <= 0.0 {
        return None;
    }

    let h = (hue_sin[best].atan2(hue_cos[best]).to_degrees() + 360.0) % 360.0;
    let s = (saturation[best] / count[best]).clamp(SATURATION_RANGE.0, SATURATION_RANGE.1);
    let v = (value[best] / count[best]).clamp(VALUE_RANGE.0, VALUE_RANGE.1);
    Some(from_hsv(h, s, v))
}

fn hsv(color: Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (
        color.r as f32 / 255.0,
        color.g as f32 / 255.0,
        color.b as f32 / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;

    let hue = if delta <= f32::EPSILON {
        0.0
    } else if (max - r).abs() <= f32::EPSILON {
        60.0 * ((g - b) / delta % 6.0)
    } else if (max - g).abs() <= f32::EPSILON {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };

    let saturation = if max <= f32::EPSILON { 0.0 } else { delta / max };
    (if hue < 0.0 { hue + 360.0 } else { hue }, saturation, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> Rgb {
    let chroma = v * s;
    let second = chroma * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let match_value = v - chroma;
    let (r, g, b) = match (h / 60.0) as i32 % 6 {
        0 => (chroma, second, 0.0),
        1 => (second, chroma, 0.0),
        2 => (0.0, chroma, second),
        3 => (0.0, second, chroma),
        4 => (second, 0.0, chroma),
        _ => (chroma, 0.0, second),
    };
    Rgb {
        r: ((r + match_value) * 255.0).round() as u8,
        g: ((g + match_value) * 255.0).round() as u8,
        b: ((b + match_value) * 255.0).round() as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(r: u8, g: u8, b: u8) -> Rgb {
        Rgb { r, g, b }
    }

    #[test]
    fn wallpaper_of_the_kde_applet_config_is_found() {
        let text = "\
[Containments][1][Wallpaper][a2n.blur][General]
ActiveColorColor=#000000
Image=file:///usr/share/wallpapers/night.png
SlidePaths=/usr/share/wallpapers/

[Containments][1][Applets][9]
url=file:///home/jic/notes.txt
";
        assert_eq!(
            plasma_wallpapers(text),
            vec![PathBuf::from("/usr/share/wallpapers/night.png")]
        );
    }

    #[test]
    fn image_kde_wallpaper_of_the_plugin_and_of_plasmarc_are_both_read() {
        let text = "\
[Containments][2][Wallpaper][org.kde.image][General]
url=\"/usr/share/wallpapers/day.png\"
";
        assert_eq!(
            plasma_wallpapers(text),
            vec![PathBuf::from("/usr/share/wallpapers/day.png")]
        );
        let text = "[Wallpaper]\npre1File=/usr/share/wallpapers/old.png\n";
        assert_eq!(
            plasma_wallpapers(text),
            vec![PathBuf::from("/usr/share/wallpapers/old.png")]
        );
    }

    #[test]
    fn only_local_paths_are_kept() {
        assert_eq!(path_of("file:///a/b.png"), Some(PathBuf::from("/a/b.png")));
        assert_eq!(path_of("\"/a/b.png\""), Some(PathBuf::from("/a/b.png")));
        assert_eq!(path_of("stroll://pics"), None);
        assert_eq!(path_of("wallpapers/b.png"), None);
        assert_eq!(path_of(""), None);
    }

    #[test]
    fn the_widest_color_family_wins() {
        let mut colors = vec![rgb(0, 120, 140); 90];
        colors.extend(std::iter::repeat_n(rgb(200, 40, 40), 10));
        let accent = pick_accent(&colors).expect("there is a color family");
        assert!(
            accent.g > accent.r && accent.b > accent.r,
            "бирюзовое большинство дало {accent:?}"
        );
    }

    #[test]
    fn grey_and_black_give_no_accent() {
        let colors = [rgb(0, 0, 0), rgb(30, 30, 30), rgb(128, 128, 128), rgb(250, 250, 250)];
        assert_eq!(pick_accent(&colors), None);
        assert_eq!(pick_accent(&[]), None);
    }

    #[test]
    fn the_accent_stays_readable_on_any_background() {
        // Чистый электрик слишком ярок и перенасыщен для текста поверх фона.
        let accent = pick_accent(&[rgb(0, 0, 255); 40]).expect("blue is a color family");
        // цвет хранится в 8 битах, поэтому границы допускают погрешность округления
        let (_, s, v) = hsv(accent);
        assert!((0.39..=0.81).contains(&s), "насыщенность {s} вне диапазона");
        assert!((0.54..=0.86).contains(&v), "яркость {v} вне диапазона");
        assert!(accent.b > accent.r && accent.b > accent.g, "это не синий? {accent:?}");

        // Почти чёрные обои не должны дать невидимый акцент.
        let accent = pick_accent(&[rgb(20, 40, 60); 40]).expect("dark blue is a color family");
        let (_, _, v) = hsv(accent);
        assert!(v >= 0.54, "яркость {v} слишком мала для акцента");
    }

    #[test]
    fn red_on_both_ends_of_the_wheel_stays_red() {
        let colors = [from_hsv(355.0, 0.6, 0.7), from_hsv(5.0, 0.6, 0.7)];
        let accent = pick_accent(&colors).expect("red is a color family");
        let (h, _, _) = hsv(accent);
        assert!(
            h > 340.0 || h < 20.0,
            "оттенок {h} уехал из красного в бирюзовый"
        );
    }

    #[test]
    fn nearby_hues_do_not_split_into_two_groups() {
        let mut colors = Vec::new();
        for degree in 0..30 {
            colors.push(from_hsv(88.0 + degree as f32 * 0.2, 0.5, 0.6));
        }
        let accent = pick_accent(&colors).expect("one wide green group");
        let (h, _, _) = hsv(accent);
        assert!(h > 80.0 && h < 100.0, "оттенок {h} уехал из зелёного");
    }
}
