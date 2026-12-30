#![windows_subsystem = "windows"]

mod config;

use config::Config;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIconBuilder};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, LPARAM, LRESULT, WPARAM};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VK_CONTROL, VK_MENU, VK_SHIFT, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const CF_UNICODETEXT_ID: u32 = 13;

static TARGET_SCAN_CODE: AtomicU32 = AtomicU32::new(0x29);
static ALLOW_MODIFIERS: AtomicBool = AtomicBool::new(true);
static IS_RECORDING: AtomicBool = AtomicBool::new(false);
static CAPTURE_NEXT_KEY: AtomicBool = AtomicBool::new(false);
static CAPTURED_SCAN_CODE: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, PartialEq)]
enum AppState {
    Idle,
    Recording,
    Processing,
    CapturingKey,
}

struct SharedState {
    config: Config,
    models: Option<Arc<tinyasr::Models>>,
    model_error: Option<String>,
    stream_queue: VecDeque<f32>,
    recording_active: bool,
    current_db: f32,
    app_state: AppState,
    show_settings_window: bool,
}

static SHARED: OnceLock<Arc<Mutex<SharedState>>> = OnceLock::new();

fn shared() -> &'static Arc<Mutex<SharedState>> {
    SHARED.get().expect("Shared state not initialized")
}

fn make_tone_wav(freq_start: f32, freq_end: f32, duration_ms: u32, volume: f32) -> Vec<u8> {
    let sample_rate = 22050u32;
    let num_samples = (sample_rate * duration_ms) / 1000;
    let data_size = num_samples * 2;
    let file_size = 36 + data_size;

    let mut wav = Vec::with_capacity(44 + data_size as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&file_size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());

    let vol = volume.clamp(0.0, 1.0) * 14000.0;
    let mut phase = 0.0f32;
    for i in 0..num_samples {
        let t = i as f32 / num_samples as f32;
        let freq = freq_start + (freq_end - freq_start) * t;
        let env = (t * std::f32::consts::PI).sin();
        phase += 2.0 * std::f32::consts::PI * freq / sample_rate as f32;
        let sample = (phase.sin() * env * vol) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

fn play_cue(start: bool, enabled: bool, volume: f32) {
    if !enabled || volume <= 0.01 {
        return;
    }
    std::thread::spawn(move || {
        let wav = if start {
            make_tone_wav(520.0, 780.0, 70, volume)
        } else {
            make_tone_wav(740.0, 460.0, 70, volume)
        };
        unsafe {
            let _ = PlaySoundW(
                windows::core::PCWSTR(wav.as_ptr() as *const u16),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
        std::thread::sleep(Duration::from_millis(110));
    });
}
fn scan_code_label(sc: u32) -> String {
    match sc {
        0x29 => "Ё / `".to_string(),
        0x01 => "Esc".to_string(),
        0x3A => "CapsLock".to_string(),
        0x3B..=0x44 => format!("F{}", sc - 0x3A),
        0x57 => "F11".to_string(),
        0x58 => "F12".to_string(),
        0x39 => "Space".to_string(),
        _ => format!("Клавиша (ScanCode: 0x{:02X})", sc),
    }
}

fn modifiers_pressed() -> bool {
    unsafe {
        let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
        let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
        let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
        shift || ctrl || alt
    }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = *(lparam.0 as *const KBDLLHOOKSTRUCT);
        let msg = wparam.0 as u32;
        let is_key_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_key_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        if CAPTURE_NEXT_KEY.load(Ordering::SeqCst) && is_key_down {
            if kb.scanCode != 0x2A && kb.scanCode != 0x36 && kb.scanCode != 0x1D && kb.scanCode != 0x38 {
                CAPTURED_SCAN_CODE.store(kb.scanCode, Ordering::SeqCst);
                CAPTURE_NEXT_KEY.store(false, Ordering::SeqCst);
                return LRESULT(1);
            }
        }

        let target_sc = TARGET_SCAN_CODE.load(Ordering::SeqCst);
        if kb.scanCode == target_sc {
            if ALLOW_MODIFIERS.load(Ordering::SeqCst)
                && modifiers_pressed()
                && !IS_RECORDING.load(Ordering::SeqCst)
            {
                return CallNextHookEx(None, code, wparam, lparam);
            }

            if is_key_down {
                if !IS_RECORDING.swap(true, Ordering::SeqCst) {
                    on_record_start();
                }
                return LRESULT(1);
            } else if is_key_up {
                if IS_RECORDING.swap(false, Ordering::SeqCst) {
                    on_record_stop();
                }
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

// Потоковое распознавание: стартует сразу при нажатии и обрабатывает звук в реальном времени
fn on_record_start() {
    let (sound_en, sound_vol, models_opt, lang, beam, typing_cfg) = {
        let mut st = shared().lock().unwrap();
        st.stream_queue.clear();
        st.recording_active = true;
        st.app_state = AppState::Recording;
        (
            st.config.sound.enabled,
            st.config.sound.volume,
            st.models.clone(),
            st.config.general.language.clone(),
            st.config.general.beam_size,
            st.config.typing.clone(),
        )
    };
    play_cue(true, sound_en, sound_vol);

    std::thread::spawn(move || {
        let Some(models) = models_opt else {
            let mut st = shared().lock().unwrap();
            st.app_state = AppState::Idle;
            return;
        };

        let opts = tinyasr::Options {
            beam,
            ..Default::default()
        };
        let Ok(mut session) = tinyasr::Session::new(&models, &lang, opts) else {
            let mut st = shared().lock().unwrap();
            st.app_state = AppState::Idle;
            return;
        };

        let mut words = Vec::new();
        let mut total_samples = 0usize;

        loop {
            let (chunk, still_recording) = {
                let mut st = shared().lock().unwrap();
                let data: Vec<f32> = st.stream_queue.drain(..).collect();
                (data, st.recording_active)
            };

            if !chunk.is_empty() {
                total_samples += chunk.len();
                for ev in session.push(&chunk) {
                    match ev {
                        tinyasr::Event::Commit(w) => words.extend(w),
                        tinyasr::Event::Replace(w) => words = w,
                        _ => {}
                    }
                }
            } else if !still_recording {
                break;
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }

        // Кнопка отпущена — дожимаем хвост фразы (занимает миллисекунды)
        if total_samples >= 2400 {
            for ev in session.finish() {
                match ev {
                    tinyasr::Event::Commit(w) => words.extend(w),
                    tinyasr::Event::Replace(w) => words = w,
                    _ => {}
                }
            }

            let mut out = String::new();
            for (i, w) in words.iter().enumerate() {
                if i > 0 && !w.join {
                    out.push(' ');
                }
                out.push_str(&w.text);
            }

            let mut trimmed = out.trim().to_string();
            if !trimmed.is_empty() {
                if typing_cfg.strip_trailing_period && trimmed.ends_with('.') {
                    trimmed.pop();
                }
                if typing_cfg.trailing_space {
                    trimmed.push(' ');
                }

                if typing_cfg.method == "unicode" {
                    type_unicode_text(&trimmed, typing_cfg.keystroke_delay_ms);
                } else {
                    paste_text_instant(&trimmed);
                }
            }
        }

        let mut st = shared().lock().unwrap();
        if st.app_state == AppState::Processing {
            st.app_state = AppState::Idle;
        }
    });
}

fn on_record_stop() {
    let (sound_en, sound_vol) = {
        let mut st = shared().lock().unwrap();
        st.recording_active = false;
        st.app_state = AppState::Processing;
        (st.config.sound.enabled, st.config.sound.volume)
    };
    play_cue(false, sound_en, sound_vol);
}
unsafe fn get_clipboard_text() -> Option<String> {
    if OpenClipboard(None).is_err() {
        return None;
    }
    let res = (|| {
        let handle = GetClipboardData(CF_UNICODETEXT_ID).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hglobal);
        Some(text)
    })();
    let _ = CloseClipboard();
    res
}

unsafe fn set_clipboard_text(text: &str) -> bool {
    if OpenClipboard(None).is_err() {
        return false;
    }
    let ok = (|| {
        let _ = EmptyClipboard();
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = utf16.len() * 2;
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        let _ = GlobalUnlock(hmem);
        SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0)).is_ok()
    })();
    let _ = CloseClipboard();
    ok
}

// Мгновенная вставка всей фразы целиком через Ctrl+V с восстановлением буфера обмена
fn paste_text_instant(text: &str) {
    unsafe {
        let prev_clip = get_clipboard_text();
        if !set_clipboard_text(text) {
            type_unicode_text(text, 0);
            return;
        }

        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_CONTROL,
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_V,
                        wScan: 0,
                        dwFlags: Default::default(),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_V,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_CONTROL,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);

        if let Some(old) = prev_clip {
            std::thread::sleep(Duration::from_millis(120));
            let _ = set_clipboard_text(&old);
        }
    }
}

fn type_unicode_text(text: &str, delay_ms: u64) {
    for code_unit in text.encode_utf16() {
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: Default::default(),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: Default::default(),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
    }
}

fn load_tinyasr_models(cfg: &Config) -> Result<Arc<tinyasr::Models>, String> {
    let exe_dir = std::env::current_exe()
        .unwrap_or_default()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();

    let model_path = exe_dir.join(&cfg.general.model_path);
    let vad_path = exe_dir.join(&cfg.general.vad_path);

    let mut models = tinyasr::Models::load_file(&model_path, &vad_path)
        .map_err(|e| format!("Ошибка загрузки модели ({}): {}", cfg.general.model_path, e))?;
    models.set_threads(cfg.general.threads.max(1));
    Ok(Arc::new(models))
}

fn start_audio_capture(device_name: String) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let device = if device_name == "default" {
        host.default_input_device()?
    } else {
        host.input_devices()
            .ok()?
            .find(|d| d.name().map(|n| n == device_name).unwrap_or(false))
            .or_else(|| host.default_input_device())?
    };

    let config = device.default_input_config().ok()?;
    let in_rate = config.sample_rate().0 as f32;
    let channels = config.channels() as usize;
    let out_rate = 16000.0f32;
    let ratio = in_rate / out_rate;

    let mut pos = 0.0f32;
    let mut mono_hist: Vec<f32> = Vec::new();

    let stream = device
        .build_input_stream(
            &config.into(),
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                for frame in data.chunks(channels) {
                    let sum: f32 = frame.iter().sum();
                    mono_hist.push(sum / channels as f32);
                }

                let mut resampled = Vec::new();
                while (pos + 1.0) < mono_hist.len() as f32 {
                    let idx = pos as usize;
                    let frac = pos - idx as f32;
                    let s = mono_hist[idx] * (1.0 - frac) + mono_hist[idx + 1] * frac;
                    resampled.push(s);
                    pos += ratio;
                }
                let consumed = pos as usize;
                if consumed > 0 && consumed <= mono_hist.len() {
                    mono_hist.drain(0..consumed);
                    pos -= consumed as f32;
                }

                if resampled.is_empty() {
                    return;
                }

                let mut st = shared().lock().unwrap();
                let gain = st.config.audio.mic_gain;
                let gate_db = st.config.audio.noise_gate_db;

                let mut sum_sq = 0.0f32;
                for s in &mut resampled {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                    sum_sq += *s * *s;
                }
                let rms = (sum_sq / resampled.len() as f32).sqrt().max(1e-7);
                let db = 20.0 * rms.log10();
                st.current_db = db;

                if st.recording_active {
                    if db < gate_db {
                        st.stream_queue.extend(std::iter::repeat(0.0).take(resampled.len()));
                    } else {
                        st.stream_queue.extend(resampled);
                    }
                }
            },

            |_err| {},
            None,
        )
        .ok()?;

    stream.play().ok()?;
    Some(stream)
}
fn make_tray_icon(state: AppState) -> Icon {
    let (r, g, b) = match state {
        AppState::Idle => (60, 180, 110),
        AppState::Recording => (230, 60, 60),
        AppState::Processing => (240, 180, 40),
        AppState::CapturingKey => (60, 140, 240),
    };
    let size = 16usize;
    let mut rgba = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - 7.5;
            let dy = y as f32 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 6.5 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    Icon::from_rgba(rgba, size as u32, size as u32).unwrap()
}

struct SettingsApp;

impl eframe::App for SettingsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(60));
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut st = shared().lock().unwrap();
            ui.heading("TinyVoice — Настройки звука");
            ui.add_space(6.0);

            if let Some(ref err) = st.model_error {
                ui.colored_label(egui::Color32::RED, err);
                ui.add_space(6.0);
            }

            let mut changed = false;

            ui.label(format!(
                "Чувствительность микрофона: {:.1}x",
                st.config.audio.mic_gain
            ));
            if ui
                .add(egui::Slider::new(&mut st.config.audio.mic_gain, 0.5..=5.0))
                .changed()
            {
                changed = true;
            }

            ui.add_space(6.0);
            ui.label(format!(
                "Уровень шума (порог): {:.0} дБ",
                st.config.audio.noise_gate_db
            ));
            if ui
                .add(egui::Slider::new(
                    &mut st.config.audio.noise_gate_db,
                    -85.0..=-20.0,
                ))
                .changed()
            {
                changed = true;
            }

            ui.add_space(8.0);
            let norm_level = ((st.current_db + 85.0) / 85.0).clamp(0.0, 1.0);
            let bar_color = if st.current_db >= st.config.audio.noise_gate_db {
                egui::Color32::from_rgb(60, 200, 110)
            } else {
                egui::Color32::GRAY
            };
            ui.label(format!("Текущий сигнал: {:.0} дБ", st.current_db));
            ui.add(egui::ProgressBar::new(norm_level).fill(bar_color));

            ui.add_space(8.0);
            if ui
                .checkbox(
                    &mut st.config.sound.enabled,
                    "Звуковой сигнал при зажатии и отпускании",
                )
                .changed()
            {
                changed = true;
            }

            if changed {
                st.config.save();
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Закрыть в трей").clicked() {
                    st.show_settings_window = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });

        if ctx.input(|i| i.viewport().close_requested()) {
            shared().lock().unwrap().show_settings_window = false;
        }
    }
}
fn main() {
    let cfg = Config::load_or_create();
    TARGET_SCAN_CODE.store(cfg.hotkey.scan_code, Ordering::SeqCst);
    ALLOW_MODIFIERS.store(cfg.hotkey.allow_with_modifiers, Ordering::SeqCst);

    let (models, model_error) = match load_tinyasr_models(&cfg) {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(e)),
    };

    let state = Arc::new(Mutex::new(SharedState {
        config: cfg.clone(),
        models,
        model_error,
        stream_queue: VecDeque::new(),
        recording_active: false,
        current_db: -85.0,
        app_state: AppState::Idle,
        show_settings_window: false,
    }));
    let _ = SHARED.set(state);

    std::thread::spawn(move || {
        let mut _audio_stream = start_audio_capture(cfg.audio.device.clone());

        let hook =
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0).ok() };

        let tray_menu = Menu::new();
        let status_item = MenuItem::new("Статус: Готов (2 ядра)", false, None);

        let hk_sub = Submenu::new(format!("Клавиша: {}", cfg.hotkey.key_name), true);
        let hk_yo = MenuItem::with_id("hk_0x29", "Ё / ` (по умолчанию)", true, None);
        let hk_f9 = MenuItem::with_id("hk_0x43", "F9", true, None);
        let hk_caps = MenuItem::with_id("hk_0x3A", "CapsLock", true, None);
        let hk_custom = MenuItem::with_id("hk_capture", "Назначить свою клавишу...", true, None);
        let _ = hk_sub.append_items(&[
            &hk_yo,
            &hk_f9,
            &hk_caps,
            &PredefinedMenuItem::separator(),
            &hk_custom,
        ]);

        let mic_sub = Submenu::new("Микрофон", true);
        let mic_default = CheckMenuItem::with_id(
            "mic_default",
            "По умолчанию (Система)",
            true,
            cfg.audio.device == "default",
            None,
        );
        let _ = mic_sub.append(&mic_default);

        let mut mic_items: Vec<(String, CheckMenuItem)> =
            vec![("default".to_string(), mic_default)];
        if let Ok(devices) = cpal::default_host().input_devices() {
            for (idx, dev) in devices.enumerate() {
                if let Ok(name) = dev.name() {
                    let id = format!("mic_dev_{}", idx);
                    let checked = cfg.audio.device == name;
                    let item = CheckMenuItem::with_id(&id, &name, true, checked, None);
                    let _ = mic_sub.append(&item);
                    mic_items.push((name, item));
                }
            }
        }

        let settings_item = MenuItem::with_id("open_settings", "Настройки звука...", true, None);
        let reload_model_item =
            MenuItem::with_id("reload_model", "Перезагрузить модель", true, None);
        let open_cfg_item = MenuItem::with_id("open_config", "Открыть config.toml", true, None);
        let quit_item = MenuItem::with_id("quit", "Выход", true, None);

        let _ = tray_menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &hk_sub,
            &mic_sub,
            &settings_item,
            &PredefinedMenuItem::separator(),
            &reload_model_item,
            &open_cfg_item,
            &quit_item,
        ]);

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(tray_menu))
            .with_tooltip("TinyVoice — Голосовая диктовка")
            .with_icon(make_tray_icon(AppState::Idle))
            .build()
            .expect("Failed to create tray icon");

        let mut last_visual_state = AppState::Idle;

        loop {
            unsafe {
                let mut msg = MSG::default();
                while peek_message_compat(&mut msg) {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            let captured = CAPTURED_SCAN_CODE.swap(0, Ordering::SeqCst);
            if captured != 0 {
                TARGET_SCAN_CODE.store(captured, Ordering::SeqCst);
                let label = scan_code_label(captured);
                hk_sub.set_text(format!("Клавиша: {}", label));
                let mut st = shared().lock().unwrap();
                st.config.hotkey.scan_code = captured;
                st.config.hotkey.key_name = label;
                st.config.save();
                st.app_state = AppState::Idle;
            }

            let cur_state = shared().lock().unwrap().app_state;
            if cur_state != last_visual_state {
                let _ = tray.set_icon(Some(make_tray_icon(cur_state)));
                last_visual_state = cur_state;
            }

            if let Ok(event) = MenuEvent::receiver().try_recv() {
                let id = event.id.0.as_str();
                match id {
                    "hk_0x29" | "hk_0x43" | "hk_0x3A" => {
                        let sc = u32::from_str_radix(&id[5..], 16).unwrap_or(0x29);
                        TARGET_SCAN_CODE.store(sc, Ordering::SeqCst);
                        let label = scan_code_label(sc);
                        hk_sub.set_text(format!("Клавиша: {}", label));
                        let mut st = shared().lock().unwrap();
                        st.config.hotkey.scan_code = sc;
                        st.config.hotkey.key_name = label;
                        st.config.save();
                    }
                    "hk_capture" => {
                        CAPTURE_NEXT_KEY.store(true, Ordering::SeqCst);
                        shared().lock().unwrap().app_state = AppState::CapturingKey;
                        hk_sub.set_text("Нажмите любую клавишу...");
                    }
                    "open_settings" => {
                        shared().lock().unwrap().show_settings_window = true;
                    }
                    "reload_model" => {
                        let mut st = shared().lock().unwrap();
                        match load_tinyasr_models(&st.config) {
                            Ok(m) => {
                                st.models = Some(m);
                                st.model_error = None;
                            }
                            Err(e) => {
                                st.model_error = Some(e);
                                st.show_settings_window = true;
                            }
                        }
                    }
                    "open_config" => {
                        let _ = std::process::Command::new("notepad.exe")
                            .arg(Config::file_path())
                            .spawn();
                    }
                    "quit" => {
                        if let Some(h) = hook {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        std::process::exit(0);
                    }
                    _ => {
                        for (dev_name, item) in &mic_items {
                            if item.id().0 == id {
                                for (other_name, other_item) in &mic_items {
                                    other_item.set_checked(other_name == dev_name);
                                }
                                _audio_stream = start_audio_capture(dev_name.clone());
                                let mut st = shared().lock().unwrap();
                                st.config.audio.device = dev_name.clone();
                                st.config.save();
                                break;
                            }
                        }
                    }
                }
            }

            std::thread::sleep(Duration::from_millis(15));
        }
    });

    loop {
        let should_open = shared().lock().unwrap().show_settings_window;
        if should_open {
            let native_options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_inner_size([340.0, 250.0])
                    .with_resizable(false)
                    .with_always_on_top(),
                ..Default::default()
            };
            let _ = eframe::run_native(
                "TinyVoice — Настройки",
                native_options,
                Box::new(|_cc| Ok(Box::new(SettingsApp))),
            );
            shared().lock().unwrap().show_settings_window = false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

unsafe fn peek_message_compat(msg: *mut MSG) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};
    PeekMessageW(msg, None, 0, 0, PM_REMOVE).as_bool()
}
