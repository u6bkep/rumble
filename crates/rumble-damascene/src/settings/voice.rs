//! Voice tab: voice mode, encoder, and network settings.

use super::*;

/// `ptt_bound` — whether any push-to-talk shortcut row exists that could
/// plausibly fire (computed by the caller from the pending keyboard
/// settings + Wayland portal status). Drives the honest PTT copy: there
/// is no seeded default binding, so claiming one would be a lie.
pub(super) fn render_voice(pending: &PendingSettings, ptt_bound: bool) -> El {
    let mode_slug = match pending.voice_mode {
        PersistentVoiceMode::PushToTalk => "ptt",
        PersistentVoiceMode::Continuous => "cont",
    };
    let bitrate_slug = bitrate_slug(pending.audio.bitrate);

    let mode_note: El = match pending.voice_mode {
        PersistentVoiceMode::PushToTalk if !ptt_bound => {
            // Warning, not muted: an unbound PTT means the user cannot
            // transmit at all in this mode.
            paragraph(
                "No push-to-talk key is bound — you won't be able to transmit. Add a Push-to-Talk shortcut in the \
                 Shortcuts tab.",
            )
            .text_color(tokens::WARNING)
            .font_size(tokens::TEXT_XS.size)
        }
        PersistentVoiceMode::PushToTalk => paragraph("Hold your push-to-talk key (see the Shortcuts tab) to transmit.")
            .muted()
            .font_size(tokens::TEXT_XS.size),
        PersistentVoiceMode::Continuous => paragraph(
            "Always transmitting. Enable a gate stage (RNNoise voice gate or noise gate) in the Processing tab to \
             suppress silence.",
        )
        .muted()
        .font_size(tokens::TEXT_XS.size),
    };

    column([
        section_card(
            "Voice mode",
            [
                tabs_list(
                    KEY_VOICE_MODE_TABS,
                    &mode_slug,
                    [("ptt", "Push-to-Talk"), ("cont", "Continuous")],
                ),
                mode_note,
            ],
        ),
        section_card(
            "Encoder",
            [
                field_row(
                    "Bitrate",
                    tabs_list(
                        KEY_BITRATE_TABS,
                        &bitrate_slug,
                        [
                            ("low", "24 kbps"),
                            ("medium", "32 kbps"),
                            ("high", "64 kbps"),
                            ("very-high", "96 kbps"),
                        ],
                    )
                    .width(Size::Fixed(360.0)),
                ),
                field_row(
                    format!("Complexity ({})", pending.audio.encoder_complexity),
                    slider(KEY_VOICE_COMPLEXITY, pending.audio.encoder_complexity as f32 / 10.0)
                        .width(Size::Fixed(280.0)),
                ),
                paragraph("Higher complexity = better quality, more CPU. Range 0–10.")
                    .muted()
                    .font_size(tokens::TEXT_XS.size),
            ],
        ),
        section_card(
            "Network",
            [
                field_row(
                    "Forward Error Correction",
                    switch(KEY_VOICE_FEC, pending.audio.fec_enabled),
                ),
                field_row(
                    format!(
                        "Jitter buffer ({} packets · ~{}ms)",
                        pending.audio.jitter_buffer_delay_packets,
                        pending.audio.jitter_buffer_delay_packets * 20
                    ),
                    slider(
                        KEY_VOICE_JITTER,
                        (pending.audio.jitter_buffer_delay_packets as f32 - 1.0) / 9.0,
                    )
                    .width(Size::Fixed(280.0)),
                ),
                field_row(
                    format!("Expected packet loss ({}%)", pending.audio.packet_loss_percent),
                    slider(KEY_VOICE_PACKET_LOSS, pending.audio.packet_loss_percent as f32 / 25.0)
                        .width(Size::Fixed(280.0)),
                ),
            ],
        ),
    ])
    .gap(tokens::SPACE_3)
    .width(Size::Fill(1.0))
}
