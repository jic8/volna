use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gst::glib;
use gst::prelude::*;

pub enum Event {
    Playing(bool),
    Eos,
    Tags {
        title: Option<String>,
        artist: Option<String>,
    },
    Error(String),
}

/// Обёртка над playbin: воспроизведение, перемотка, скорость с сохранением тона.
pub struct Player {
    inner: Rc<Inner>,
}

struct Inner {
    playbin: RefCell<gst::Element>,
    watch: RefCell<Option<gst::bus::BusWatchGuard>>,
    rate: Cell<f64>,
    rate_pending: Cell<bool>,
    volume: Cell<f64>,
    handler: RefCell<Option<Box<dyn Fn(Event)>>>,
}

/// playbin в обычном оформлении: вместо видео — fakesink, для скорости — scaletempo.
fn make_playbin(volume: f64) -> gst::Element {
    let playbin = gst::ElementFactory::make("playbin")
        .property("video-sink", gst::ElementFactory::make("fakesink").build().unwrap())
        .property("volume", volume)
        .build()
        .expect("playbin element is missing");
    // scaletempo сохраняет высоту тона при изменении скорости
    if let Ok(scaletempo) = gst::ElementFactory::make("scaletempo").build() {
        playbin.set_property("audio-filter", scaletempo);
    }
    playbin
}

impl Player {
    pub fn new() -> Self {
        let inner = Rc::new(Inner {
            playbin: RefCell::new(make_playbin(1.0)),
            watch: RefCell::new(None),
            rate: Cell::new(1.0),
            rate_pending: Cell::new(false),
            volume: Cell::new(1.0),
            handler: RefCell::new(None),
        });
        inner.watch_bus();
        Self { inner }
    }

    pub fn connect_event(&self, f: impl Fn(Event) + 'static) {
        self.inner.handler.replace(Some(Box::new(f)));
    }

    pub fn load(&self, uri: &str, autoplay: bool) {
        self.inner.restart();
        self.inner.rate_pending.set(self.inner.rate.get() != 1.0);
        let playbin = self.inner.pipeline();
        playbin.set_property("uri", uri);
        let state = if autoplay {
            gst::State::Playing
        } else {
            gst::State::Paused
        };
        let _ = playbin.set_state(state);
    }

    /// Пауза и возврат в начало трека.
    pub fn rewind(&self) {
        let _ = self.inner.pipeline().set_state(gst::State::Paused);
        self.seek(gst::ClockTime::ZERO);
    }

    pub fn stop(&self) {
        self.inner.restart();
    }

    pub fn toggle(&self) {
        let state = if self.is_playing() {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        let _ = self.inner.pipeline().set_state(state);
    }

    pub fn is_playing(&self) -> bool {
        let (_, current, pending) = self.inner.pipeline().state(gst::ClockTime::ZERO);
        let target = if pending == gst::State::VoidPending {
            current
        } else {
            pending
        };
        target == gst::State::Playing
    }

    pub fn position(&self) -> Option<gst::ClockTime> {
        self.inner.pipeline().query_position()
    }

    pub fn duration(&self) -> Option<gst::ClockTime> {
        self.inner.pipeline().query_duration()
    }

    pub fn seek(&self, pos: gst::ClockTime) {
        self.inner.seek(pos);
    }

    /// Перематывает на `offset` и возвращает новую позицию.
    pub fn skip(&self, offset: gst::ClockTime, forward: bool) -> Option<gst::ClockTime> {
        let (Some(pos), Some(dur)) = (self.position(), self.duration()) else {
            return None;
        };
        let target = if forward {
            (pos + offset).min(dur)
        } else {
            pos.saturating_sub(offset)
        };
        self.seek(target);
        Some(target)
    }

    pub fn set_rate(&self, rate: f64) {
        self.inner.rate.set(rate);
        if let Some(pos) = self.position() {
            self.seek(pos);
        }
    }

    /// `volume` в диапазоне 0..1, шкала кубическая — так громкость воспринимается линейно.
    pub fn set_volume(&self, volume: f64) {
        self.inner.volume.set(volume.powi(3));
        self.inner.pipeline().set_property("volume", volume.powi(3));
    }
}

impl Inner {
    /// Клон ссылки на текущий конвейер: borrow не должен висеть во время вызовов GStreamer.
    fn pipeline(&self) -> gst::Element {
        self.playbin.borrow().clone()
    }

    /// Меняет конвейер на новый, а прежний останавливает в отдельном потоке: на мёртвом
    /// источнике остановка тянется долго, и в потоке интерфейса встал бы весь плеер.
    fn restart(self: &Rc<Self>) {
        let old = self.playbin.replace(make_playbin(self.volume.get()));
        self.watch_bus();
        std::thread::spawn(move || {
            let _ = old.set_state(gst::State::Null);
        });
    }

    fn watch_bus(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let guard = self
            .pipeline()
            .bus()
            .expect("playbin has no bus")
            .add_watch_local(move |_, msg| {
                if let Some(inner) = weak.upgrade() {
                    inner.handle_message(msg);
                }
                glib::ControlFlow::Continue
            })
            .expect("failed to watch the bus");
        self.watch.replace(Some(guard));
    }

    fn seek(&self, pos: gst::ClockTime) {
        let _ = self.pipeline().seek(
            self.rate.get(),
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            Some(pos),
            gst::SeekType::None,
            gst::ClockTime::NONE,
        );
    }

    fn emit(&self, event: Event) {
        if let Some(handler) = self.handler.borrow().as_ref() {
            handler(event);
        }
    }

    fn handle_message(self: &Rc<Self>, msg: &gst::Message) {
        use gst::MessageView;

        match msg.view() {
            MessageView::Eos(_) => self.emit(Event::Eos),
            MessageView::Error(err) => {
                // остановка тоже уходит в поток: разбор шины не должен ждать мёртвый источник
                self.restart();
                self.emit(Event::Error(err.error().to_string()));
            }
            MessageView::Tag(tag) => {
                let tags = tag.tags();
                let title = tags.get::<gst::tags::Title>().map(|v| v.get().to_owned());
                let artist = tags.get::<gst::tags::Artist>().map(|v| v.get().to_owned());
                if title.is_some() || artist.is_some() {
                    self.emit(Event::Tags { title, artist });
                }
            }
            MessageView::AsyncDone(_) => {
                // скорость сбрасывается при загрузке нового потока — применяем после preroll
                if self.rate_pending.replace(false) {
                    if let Some(pos) = self.pipeline().query_position() {
                        self.seek(pos);
                    }
                }
            }
            MessageView::StateChanged(change) if self.is_source(msg) => {
                self.emit(Event::Playing(change.current() == gst::State::Playing));
            }
            _ => {}
        }
    }

    fn is_source(&self, msg: &gst::Message) -> bool {
        msg.src() == Some(self.pipeline().upcast_ref())
    }
}


/// Проверка смены трека: нужен GStreamer и живой источник, поэтому под `ignore`.
/// Запуск: `cargo test -- --ignored --test-threads=1`
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    /// mono WAV на `seconds` секунд; у `streaming` варианта длина неизвестна, и EOS не приходит.
    fn wav(seconds: u64, streaming: bool) -> Vec<u8> {
        let rate = 8000u32;
        let data: Vec<u8> = (0..rate as usize * seconds as usize)
            .flat_map(|i| {
                let value = (9000.0 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin()) as i16;
                value.to_le_bytes()
            })
            .collect();
        let unknown = 0xFFFF_FFFFu32;
        let sizes = |len: u32, stream: bool| -> u32 { if stream { unknown } else { len } };
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&sizes(36 + data.len() as u32, streaming).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&[1, 0, 1, 0]);
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&[2, 0, 16, 0]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&sizes(data.len() as u32, streaming).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn fifo(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("volna-player-{name}"));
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
        format!("file://{}", path.display())
    }

    #[test]
    #[ignore = "нужен GStreamer; cargo test -- --ignored --test-threads=1"]
    fn switching_away_from_a_silent_source_does_not_wait_for_it() {
        let stall = fifo("stall");
        let payload = wav(3, true);
        let feeder_path = stall.clone();
        // три секунды данных, потом тишина при открытом источнике
        std::thread::spawn(move || {
            use std::io::Write;
            let Ok(mut writer) = std::fs::OpenOptions::new().write(true).open(&feeder_path) else { return };
            let _ = writer.write_all(&payload);
            let _ = writer.flush();
            std::thread::sleep(std::time::Duration::from_secs(25));
        });

        let sound = std::env::temp_dir().join("volna-player-tone.wav");
        std::fs::write(&sound, wav(2, false)).unwrap();

        gst::init().ok();
        let player = Player::new();
        player.load(&uri_of(&stall), true);
        std::thread::sleep(std::time::Duration::from_millis(1500));

        let start = Instant::now();
        player.load(&uri_of(&sound), true);
        let elapsed = start.elapsed();

        // трек должен начаться: конвейер нового файла дошёл до Playing
        let (_, current, pending) = player.inner.pipeline().state(gst::ClockTime::ZERO);
        let _ = std::fs::remove_file(&sound);
        let _ = std::fs::remove_file(&stall);
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "переключение ждало мёртвый источник {:.1} с",
            elapsed.as_secs_f64()
        );
        assert!(
            current == gst::State::Playing || pending == gst::State::Playing,
            "трек не играет: current={current:?} pending={pending:?}"
        );
    }

}
