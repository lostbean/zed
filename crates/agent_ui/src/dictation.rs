use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, bail};
use audio::{AudioSettings, Recording};
use gpui::{App, Context, IntoElement, Task, Window};
use language_model::{LanguageModelProvider, LanguageModelProviderId, LanguageModelRegistry};
use settings::Settings as _;
use std::{sync::Arc, time::Duration};
use ui::{Tooltip, prelude::*};
use workspace::notifications::{NotificationId, simple_message_notification::MessageNotification};

use crate::{ToggleDictation, conversation_view::ThreadView};

/// Keeps the recording well below Gemini's 20 MB limit on requests with inline audio.
const MAX_RECORDING_DURATION: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(crate) enum Dictation {
    #[default]
    Idle,
    Starting {
        _task: Task<()>,
    },
    Recording {
        recording: Recording,
        _stop_at_limit: Task<()>,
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
                        this.dictation = Dictation::Recording {
                            recording,
                            _stop_at_limit: stop_at_limit,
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
        if transcript.is_empty() {
            return;
        }
        // The trailing space keeps consecutive dictations from running together.
        self.message_editor.update(cx, |editor, cx| {
            editor.insert_text(&format!("{transcript} "), window, cx);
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
        IconButton::new("toggle-dictation", icon)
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
            }))
    }
}
