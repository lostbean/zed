use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, bail, ensure};
use audio::{AudioSettings, Recording};
use gpui::{AnyElement, App, Context, IntoElement, Task, Window};
use language_model::{LanguageModelProvider, LanguageModelProviderId, LanguageModelRegistry};
use settings::Settings as _;
use std::{collections::VecDeque, num::NonZeroU32, sync::Arc, time::Duration};
use ui::{Tooltip, prelude::*};
use workspace::notifications::{NotificationId, simple_message_notification::MessageNotification};

use crate::{ToggleDictation, conversation_view::ThreadView};

/// Keeps the recording well below Gemini's 20 MB limit on requests with inline audio.
const MAX_RECORDING_DURATION: Duration = Duration::from_secs(5 * 60);

const LEVEL_INTERVAL: Duration = Duration::from_millis(60);
const SHOWN_LEVELS: usize = 16;
/// Microphones that work always pick up some noise, even while nobody speaks.
const SILENCE: f32 = 0.0005;

#[derive(Default)]
pub(crate) enum Dictation {
    #[default]
    Idle,
    Starting {
        _task: Task<()>,
    },
    Recording {
        recording: Recording,
        /// The latest levels, oldest first.
        levels: VecDeque<f32>,
        _stop_at_limit: Task<()>,
        _update_levels: Task<()>,
    },
    Transcribing {
        _task: Task<()>,
    },
}

struct Transcriber {
    provider: Arc<dyn LanguageModelProvider>,
    model: String,
}

impl Transcriber {
    fn from_settings(cx: &App) -> Result<Self> {
        let settings = AgentSettings::get_global(cx).speech_to_text.as_ref();
        let registry = LanguageModelRegistry::read_global(cx);
        let Some(settings) = settings else {
            return registry
                .providers()
                .into_iter()
                .filter(|provider| provider.is_authenticated(cx))
                .find_map(|provider| {
                    let model = provider.default_transcription_model(cx)?;
                    Some(Self { provider, model })
                })
                .context(
                    "Dictation needs an API key for OpenAI, Google AI, or Mistral. Add one in \
                     Settings > AI > LLM Providers.",
                );
        };

        let provider_id = LanguageModelProviderId::from(settings.provider.0.clone());
        let provider = registry
            .provider(&provider_id)
            .with_context(|| format!("Unknown dictation provider {:?}", settings.provider.0))?;
        if !provider.is_authenticated(cx) {
            bail!("{}", provider.missing_credentials_error_message());
        }
        let model = settings
            .model
            .clone()
            .or_else(|| provider.default_transcription_model(cx))
            .with_context(|| {
                format!(
                    "Set `agent.speech_to_text.model` to use {} for dictation",
                    provider.name().0
                )
            })?;
        Ok(Self { provider, model })
    }
}

pub(crate) fn unavailable_reason(cx: &App) -> Option<String> {
    let error = Transcriber::from_settings(cx).err()?;
    Some(format!("{error:#}"))
}

/// Transcribes mono 16-bit little-endian samples that another device recorded.
pub(crate) fn transcribe(samples: Vec<u8>, sample_rate: u32, cx: &mut App) -> Task<Result<String>> {
    let transcriber = match Transcriber::from_settings(cx) {
        Ok(transcriber) => transcriber,
        Err(error) => return Task::ready(Err(error)),
    };
    cx.spawn(async move |cx| {
        let wav = cx
            .background_spawn(async move {
                let sample_rate = NonZeroU32::new(sample_rate).context("Invalid sample rate")?;
                let samples = samples
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|sample| i16::from_le_bytes(*sample))
                    .collect::<Vec<_>>();
                ensure!(
                    samples.iter().any(|sample| *sample != 0),
                    "No sound was recorded. Check your microphone."
                );
                audio::encode_wav(&samples, sample_rate)
            })
            .await?;
        let transcription = cx.update(|cx| {
            transcriber
                .provider
                .transcribe_wav(transcriber.model, wav, cx)
        });
        Ok(transcription.await?.trim().to_string())
    })
}

impl ThreadView {
    pub(crate) fn toggle_dictation(
        &mut self,
        _: &ToggleDictation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.dictation {
            Dictation::Idle => self.start_dictation(window, cx),
            Dictation::Recording { .. } => self.finish_dictation(window, cx),
            Dictation::Starting { .. } | Dictation::Transcribing { .. } => {
                self.dictation = Dictation::Idle;
            }
        }
        cx.notify();
    }

    fn start_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Checked before recording so that nobody dictates into a missing API key.
        if let Err(error) = Transcriber::from_settings(cx) {
            self.show_dictation_error(error, cx);
            return;
        }
        self.dictation_position = None;
        let device_id = AudioSettings::get_global(cx).input_audio_device.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let recording = Recording::start(device_id).await;
            this.update_in(cx, |this, window, cx| {
                match recording {
                    Ok(recording) => {
                        let stop_at_limit = cx.spawn_in(window, async move |this, cx| {
                            cx.background_executor().timer(MAX_RECORDING_DURATION).await;
                            this.update_in(cx, |_, window, cx| {
                                // Finishing replaces the state that owns this task.
                                cx.defer_in(window, |this, window, cx| {
                                    this.finish_dictation(window, cx)
                                });
                            })
                            .ok();
                        });
                        let update_levels = cx.spawn(async move |this, cx| {
                            loop {
                                cx.background_executor().timer(LEVEL_INTERVAL).await;
                                if this.update(cx, Self::update_dictation_level).is_err() {
                                    break;
                                }
                            }
                        });
                        this.dictation = Dictation::Recording {
                            recording,
                            levels: VecDeque::new(),
                            _stop_at_limit: stop_at_limit,
                            _update_levels: update_levels,
                        };
                    }
                    Err(error) => {
                        this.dictation = Dictation::Idle;
                        this.show_dictation_error(error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.dictation = Dictation::Starting { _task: task };
    }

    fn update_dictation_level(&mut self, cx: &mut Context<Self>) {
        if let Dictation::Recording {
            recording, levels, ..
        } = &mut self.dictation
        {
            if levels.len() == SHOWN_LEVELS {
                levels.pop_front();
            }
            levels.push_back(recording.level());
            cx.notify();
        }
    }

    /// Shows that the microphone picks up the user's voice, because the text only appears
    /// after they finish.
    fn render_dictation_level(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let Dictation::Recording { levels, .. } = &self.dictation else {
            return None;
        };
        if levels.len() == SHOWN_LEVELS && levels.iter().all(|level| *level < SILENCE) {
            return Some(
                Label::new("No sound")
                    .size(LabelSize::Small)
                    .color(Color::Error)
                    .into_any_element(),
            );
        }
        let bars = (0..SHOWN_LEVELS).map(|index| {
            let level = (index + levels.len())
                .checked_sub(SHOWN_LEVELS)
                .and_then(|index| levels.get(index))
                .map_or(0.0, |level| bar_height(*level));
            div()
                .w(px(2.))
                .h(px(2. + 14. * level))
                .rounded_full()
                .bg(cx.theme().colors().text_accent)
        });
        Some(
            h_flex()
                .h(px(16.))
                .gap(px(1.))
                .children(bars)
                .into_any_element(),
        )
    }

    fn finish_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Dictation::Recording { recording, .. } = std::mem::take(&mut self.dictation) else {
            return;
        };
        cx.notify();
        let transcriber = match Transcriber::from_settings(cx) {
            Ok(transcriber) => transcriber,
            Err(error) => {
                self.show_dictation_error(error, cx);
                return;
            }
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let transcript = async {
                let wav = cx
                    .background_spawn(async move { recording.finish() })
                    .await?;
                let transcription = cx.update(|_, cx| {
                    transcriber
                        .provider
                        .transcribe_wav(transcriber.model, wav, cx)
                })?;
                anyhow::Ok(transcription.await?)
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.dictation = Dictation::Idle;
                match transcript {
                    Ok(transcript) => this.insert_transcript(&transcript, window, cx),
                    Err(error) => this.show_dictation_error(error, cx),
                }
                cx.notify();
            })
            .ok();
        });
        self.dictation = Dictation::Transcribing { _task: task };
    }

    pub(crate) fn insert_transcript(
        &mut self,
        transcript: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let transcript = transcript.trim();
        let position = self.dictation_position.take();
        if transcript.is_empty() {
            return;
        }
        // The trailing space keeps consecutive dictations from running together.
        self.message_editor.update(cx, |editor, cx| match position {
            Some(position) => editor.insert_paragraph_at(position, transcript, cx),
            None => editor.insert_text(&format!("{transcript} "), window, cx),
        });
    }

    fn show_dictation_error(&self, error: anyhow::Error, cx: &mut Context<Self>) {
        struct DictationError;

        log::error!("Dictation failed: {error:#}");
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_notification(NotificationId::unique::<DictationError>(), cx, |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(format!("{error:#}"), cx)
                            .with_title("Dictation Failed")
                    })
                });
            })
            .ok();
    }

    pub(crate) fn render_dictation_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (icon, color, label) = match &self.dictation {
            Dictation::Idle => (IconName::Mic, Color::Muted, "Dictate"),
            Dictation::Starting { .. } => (IconName::Mic, Color::Muted, "Cancel Dictation"),
            Dictation::Recording { .. } => (
                IconName::Stop,
                Color::Error,
                "Stop Recording and Transcribe",
            ),
            Dictation::Transcribing { .. } => {
                (IconName::LoadCircle, Color::Muted, "Cancel Transcription")
            }
        };
        let button = IconButton::new("toggle-dictation", icon)
            .icon_size(IconSize::Small)
            .icon_color(color)
            .toggle_state(matches!(self.dictation, Dictation::Recording { .. }))
            .tooltip(move |_window, cx| {
                let destination = match Transcriber::from_settings(cx) {
                    Ok(transcriber) => format!(
                        "Audio is sent to {} ({})",
                        transcriber.provider.name().0,
                        transcriber.model
                    ),
                    Err(_) => "No speech-to-text provider is configured".to_string(),
                };
                Tooltip::with_meta(label, Some(&ToggleDictation), destination, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_dictation(&ToggleDictation, window, cx);
            }));
        h_flex()
            .gap_1()
            .children(self.render_dictation_level(cx))
            .child(button)
    }
}

/// Hearing is logarithmic: quiet speech should still visibly move the bars.
fn bar_height(level: f32) -> f32 {
    const QUIETEST_DECIBELS: f32 = -50.0;
    let decibels = 20.0 * level.max(f32::MIN_POSITIVE).log10();
    (1.0 - decibels / QUIETEST_DECIBELS).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_show_quiet_speech_and_stay_in_bounds() {
        assert_eq!(bar_height(0.0), 0.0);
        assert_eq!(bar_height(1.0), 1.0);
        assert!((0.3..0.5).contains(&bar_height(0.03)));
        assert!(bar_height(0.03) < bar_height(0.3));
    }
}
