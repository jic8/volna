use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adw::prelude::*;
use gst::prelude::*;
use gtk::glib;

const SAMPLE_RATE: usize = 8000;
/// 100 значений RMS на секунду аудио
const BUCKET: usize = SAMPLE_RATE / 100;
const BAR_WIDTH: f64 = 2.0;
const BAR_STEP: f64 = 5.0;
/// Если источник молчит 50 тактов по 100 мс, данных больше не будет.
const STALL_TICKS: u32 = 50;

/// Декодирует файл в фоновом потоке и возвращает огибающую (RMS).
pub fn analyze(uri: String, cancel: Arc<AtomicBool>) -> async_channel::Receiver<Vec<f32>> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let peaks = decode_peaks(&uri, &cancel).unwrap_or_else(|err| {
            eprintln!("waveform: {err}");
            Vec::new()
        });
        let _ = tx.send_blocking(peaks);
    });
    rx
}

fn decode_peaks(uri: &str, cancel: &AtomicBool) -> Result<Vec<f32>, Box<dyn std::error::Error>> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("uridecodebin")
        .property("uri", uri)
        .build()?;
    let convert = gst::ElementFactory::make("audioconvert").build()?;
    let resample = gst::ElementFactory::make("audioresample").build()?;
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("channels", 1i32)
        .field("rate", SAMPLE_RATE as i32)
        .build();
    let sink = gst_app::AppSink::builder().caps(&caps).sync(false).build();

    pipeline.add_many([&src, &convert, &resample, sink.upcast_ref()])?;
    gst::Element::link_many([&convert, &resample, sink.upcast_ref()])?;

    let convert_weak = convert.downgrade();
    src.connect_pad_added(move |_, pad| {
        let Some(convert) = convert_weak.upgrade() else {
            return;
        };
        let is_audio = pad
            .current_caps()
            .and_then(|caps| caps.structure(0).map(|s| s.name().starts_with("audio/")))
            .unwrap_or(false);
        let sink_pad = convert.static_pad("sink").unwrap();
        if is_audio && !sink_pad.is_linked() {
            let _ = pad.link(&sink_pad);
        }
    });

    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().unwrap();

    let mut peaks = Vec::new();
    let (mut acc, mut count) = (0f32, 0usize);
    let mut idle: u32 = 0;
    let result = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("cancelled".into());
        }
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
            idle = 0;
            let Some(buffer) = sample.buffer() else { continue };
            let Ok(map) = buffer.map_readable() else { continue };
            for chunk in map.as_slice().chunks_exact(4) {
                let s = f32::from_le_bytes(chunk.try_into().unwrap());
                acc += s * s;
                count += 1;
                if count == BUCKET {
                    peaks.push((acc / BUCKET as f32).sqrt());
                    (acc, count) = (0.0, 0);
                }
            }
            continue;
        }
        if sink.is_eos() {
            break Ok(peaks);
        }
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(err) = msg.view() {
                break Err(err.error().to_string().into());
            }
        }
        idle += 1;
        if idle >= STALL_TICKS {
            break Err("источник не отдаёт данные".into());
        }
    };

    // остановка конвейера может зависнуть на мёртвом источнике, поэтому она в отдельном потоке
    std::thread::spawn(move || {
        let _ = pipeline.set_state(gst::State::Null);
    });
    result
}

#[derive(Default)]
struct State {
    peaks: Vec<f32>,
    max: f32,
    progress: f64,
    drag: Option<f64>,
}

/// Столбчатая волна с ползунком; клик и перетаскивание — перемотка.
pub struct Waveform {
    area: gtk::DrawingArea,
    state: Rc<RefCell<State>>,
}

impl Waveform {
    pub fn new() -> Self {
        let area = gtk::DrawingArea::builder()
            .hexpand(true)
            .vexpand(true)
            .cursor(&gtk::gdk::Cursor::from_name("pointer", None).unwrap())
            .build();
        let state = Rc::new(RefCell::new(State::default()));

        area.set_draw_func(glib::clone!(
            #[strong]
            state,
            move |area, cr, w, h| draw(area, cr, w as f64, h as f64, &state.borrow())
        ));

        adw::StyleManager::default().connect_accent_color_notify(glib::clone!(
            #[weak]
            area,
            move |_| area.queue_draw()
        ));

        Self { area, state }
    }

    pub fn widget(&self) -> &gtk::DrawingArea {
        &self.area
    }

    pub fn connect_seek(&self, on_seek: impl Fn(f64) + 'static) {
        let drag = gtk::GestureDrag::new();
        let fraction = |area: &gtk::DrawingArea, x: f64| (x / area.width().max(1) as f64).clamp(0.0, 1.0);

        drag.connect_drag_begin(glib::clone!(
            #[weak(rename_to = area)]
            self.area,
            #[strong(rename_to = state)]
            self.state,
            move |_, x, _| {
                state.borrow_mut().drag = Some(fraction(&area, x));
                area.queue_draw();
            }
        ));
        drag.connect_drag_update(glib::clone!(
            #[weak(rename_to = area)]
            self.area,
            #[strong(rename_to = state)]
            self.state,
            move |gesture, dx, _| {
                let (x, _) = gesture.start_point().unwrap_or_default();
                state.borrow_mut().drag = Some(fraction(&area, x + dx));
                area.queue_draw();
            }
        ));
        drag.connect_drag_end(glib::clone!(
            #[weak(rename_to = area)]
            self.area,
            #[strong(rename_to = state)]
            self.state,
            move |gesture, dx, _| {
                let (x, _) = gesture.start_point().unwrap_or_default();
                let f = fraction(&area, x + dx);
                {
                    let mut state = state.borrow_mut();
                    state.drag = None;
                    state.progress = f;
                }
                area.queue_draw();
                on_seek(f);
            }
        ));
        self.area.add_controller(drag);
    }

    pub fn set_peaks(&self, peaks: Vec<f32>) {
        let mut state = self.state.borrow_mut();
        state.max = peaks.iter().copied().fold(0.0, f32::max);
        state.peaks = peaks;
        drop(state);
        self.area.queue_draw();
    }

    pub fn set_progress(&self, progress: f64) {
        let mut state = self.state.borrow_mut();
        if (state.progress - progress).abs() > f64::EPSILON {
            state.progress = progress;
            drop(state);
            self.area.queue_draw();
        }
    }
}

fn draw(area: &gtk::DrawingArea, cr: &gtk::cairo::Context, w: f64, h: f64, state: &State) {
    let fg = area.color();
    let accent = adw::StyleManager::default().accent_color_rgba();
    let head_x = (state.drag.unwrap_or(state.progress) * w).round();

    let bars = ((w - BAR_WIDTH) / BAR_STEP).floor().max(0.0) as usize + 1;
    let len = state.peaks.len();
    let mid = h / 2.0;
    let max_height = h * 0.65;

    for i in 0..bars {
        let amp = if len == 0 || state.max <= 0.0 {
            0.0
        } else {
            let a = (i * len / bars).min(len - 1);
            let b = ((i + 1) * len / bars).clamp(a + 1, len);
            state.peaks[a..b].iter().copied().fold(0.0, f32::max) / state.max
        };

        let x = i as f64 * BAR_STEP;
        let bar_height = (amp as f64 * max_height).max(2.0);
        let color = if x + BAR_WIDTH / 2.0 < head_x { &accent } else { &fg };
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64 * 0.75,
        );
        cr.rectangle(x, mid - bar_height / 2.0, BAR_WIDTH, bar_height);
        let _ = cr.fill();
    }

    cr.set_source_rgba(
        accent.red() as f64,
        accent.green() as f64,
        accent.blue() as f64,
        1.0,
    );
    cr.rectangle((head_x - 1.0).max(0.0), 0.0, 2.0, h);
    let _ = cr.fill();
}

/// Проверки раскодировки: нужен GStreamer и живые источники, поэтому они под `ignore`.
/// Запуск: `cargo test -- --ignored --test-threads=1` (около минуты, тест про
/// незапускающийся источник ждёт 15 с специально).
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gtk::gio;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Вызывает настоящую `decode_peaks`; `None` — если за `budget_ms` она не завершилась.
    fn decode(uri: &str, budget_ms: u64) -> (Option<Result<Vec<f32>, String>>, f64) {
        gst::init().ok();
        let (tx, rx) = mpsc::channel();
        let uri = uri.to_string();
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            let result = decode_peaks(&uri, &cancel);
            let _ = tx.send(match result {
                Ok(peaks) => Ok(peaks),
                Err(err) => Err(err.to_string()),
            });
        });
        let start = Instant::now();
        let got = rx.recv_timeout(Duration::from_millis(budget_ms)).ok();
        (got, start.elapsed().as_secs_f64())
    }

    /// Отдельный поток-писатель для fifo; `keep` секунд он держит источник открытым,
    /// данных после стартовых трёх секунд больше не даёт.
    fn feed_then_silence(path: &Path, keep: u64) {
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let Ok(mut writer) = std::fs::OpenOptions::new().write(true).open(&path) else { return };
            use std::io::Write;
            let _ = writer.write_all(&wave(3, false));
            std::thread::sleep(Duration::from_secs(keep));
        });
    }

    /// Поток, который отдаёт данные без конца: EOS не наступает, источник жив.
    fn feed_forever(path: PathBuf, rounds: u32) {
        std::thread::spawn(move || {
            let Ok(mut writer) = std::fs::OpenOptions::new().write(true).open(&path) else { return };
            use std::io::Write;
            let chunk = wave(1, true);
            let _ = writer.write_all(&chunk);
            for _ in 0..rounds {
                std::thread::sleep(Duration::from_millis(150));
                if writer.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
    }

    fn fifo(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("volna-wave-{name}"));
        let _ = std::fs::remove_file(&path);
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        assert!(made, "mkfifo недоступен, проверку провести нельзя");
        path
    }

    fn uri_of(path: &Path) -> String {
        gio::File::for_path(path).uri().to_string()
    }

    /// mono WAV на `seconds` секунд; у `streaming` варианта длина в заголовке
    /// неизвестна, поэтому GStreamer не присылает EOS.
    fn wave(seconds: u64, streaming: bool) -> Vec<u8> {
        let rate = 8000u32;
        let frames = rate as usize * seconds as usize;
        let data: Vec<u8> = (0..frames)
            .flat_map(|i| {
                let value = (2000.0 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin()) as i16;
                value.to_le_bytes()
            })
            .collect();
        let unknown = 0xFFFF_FFFFu32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(if streaming { unknown } else { 36 + data.len() as u32 }).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&[1, 0, 1, 0]);
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&[2, 0, 16, 0]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(if streaming { unknown } else { data.len() as u32 }).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn ordinary_file_is_decoded_to_the_end() {
        let path = std::env::temp_dir().join("volna-wave-tone.wav");
        std::fs::write(&path, wave(4, false)).unwrap();
        let (result, _) = decode(&uri_of(&path), 30_000);
        let _ = std::fs::remove_file(&path);
        let peaks = result.expect("раскодировка не завершилась").expect("обычный файл не раскодировался");
        assert!(peaks.len() >= 300, "мало значений огибающей: {}", peaks.len());
        assert!(peaks.iter().any(|p| *p > 0.02), "огибающая пустая");
    }

    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn silent_source_gives_up_instead_of_hanging() {
        let path = fifo("silence");
        feed_then_silence(&path, 40);
        let (result, seconds) = decode(&uri_of(&path), 30_000);
        let _ = std::fs::remove_file(&path);
        let error = result.expect("источник замолчал, но раскодировка не завершилась")
            .expect_err("ожидалась ошибка молчания");
        assert!(seconds < 12.0, "слишком долго: {seconds:.1} с");
        assert!(error.contains("не отдаёт данные"), "другая ошибка: {error}");
    }

    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn broken_source_reports_its_own_error() {
        let path = std::env::temp_dir().join("volna-wave-notes.txt");
        std::fs::write(&path, "не музыка").unwrap();
        let (result, _) = decode(&uri_of(&path), 30_000);
        let _ = std::fs::remove_file(&path);
        let error = result.expect("раскодировка не завершилась").expect_err("ожидалась ошибка источника");
        assert!(!error.contains("Null"), "ошибка остановки конвейера затёрла настоящую: {error}");
    }

    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn cancel_stops_a_live_source_quickly() {
        let path = fifo("live");
        feed_forever(path.clone(), 400);
        std::thread::sleep(Duration::from_millis(700));
        gst::init().ok();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let uri = uri_of(&path);
        std::thread::spawn(move || {
            let result = decode_peaks(&uri, &flag);
            let _ = tx.send(match result {
                Ok(peaks) => Ok(peaks.len()),
                Err(err) => Err(err.to_string()),
            });
        });
        std::thread::sleep(Duration::from_millis(1500));
        cancel.store(true, Ordering::Relaxed);
        let start = Instant::now();
        let result = rx.recv_timeout(Duration::from_secs(10));
        let _ = std::fs::remove_file(&path);
        let error = result.expect("отмена не дошла до раскодировки").expect_err("живой источник должен быть отменён");
        assert!(error.contains("cancelled"), "другая ошибка: {error}");
        assert!(start.elapsed() < Duration::from_millis(1500), "отмена запоздала");
    }

    /// Граница страховки: источник, который так и не открылся, стоит внутри
    /// `set_state(Playing)`, и цикл раскодировки до него не доходит.
    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn source_that_never_opens_is_not_covered() {
        let path = fifo("dead");
        let (result, seconds) = decode(&uri_of(&path), 15_000);
        let _ = std::fs::remove_file(&path);
        assert!(result.is_none(), "источник всё-таки завершился за {seconds:.1} с");
    }
}
