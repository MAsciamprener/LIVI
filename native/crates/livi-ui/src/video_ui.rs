// SPDX-FileCopyrightText: 2025-2026 Lasse Heitgres
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

use livi_core_client::Client;
use livi_core_proto::message::{Action, MediaControl};
use std::cell::RefCell;
use std::rc::Rc;

use livi_core_proto::state::{Jellyfin, TrackOption, VideoPlayback};
use livi_ui_model::media::Pressed;
use livi_ui_model::settings::schemas::audio::VIDEO_VOLUMES;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{AppWindow, MediaText, Page, PhoneState, TrackChoice};

thread_local! {
    /// The playing Jellyfin video's tracks, to turn a picked row into an index.
    static TRACKS: RefCell<(Vec<TrackOption>, Vec<TrackOption>)> =
        const { RefCell::new((Vec::new(), Vec::new())) };
    /// The head unit's level, to step from.
    static LEVEL: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// One press of the volume panel's minus or plus.
const STEP: f64 = 0.05;

/// The head unit's level one step down or up, on the step grid.
fn stepped(level: f64, direction: i32) -> f64 {
    let steps = (level.clamp(0.0, 1.0) / STEP).round() + f64::from(direction.signum());
    (steps * STEP).clamp(0.0, 1.0)
}

/// The volume panel over the video: the head unit's level and the gains.
pub fn volume(ui: &AppWindow, level: f64, gain: f64) {
    LEVEL.set(level);
    ui.set_video_volume_percent(livi_ui_model::overlay::percent(level) as i32);
    ui.set_video_gains(rows(VIDEO_VOLUMES.iter().map(|(label, v)| TrackChoice {
        label: (*label).into(),
        on: (gain - v).abs() < 0.01,
    })));
}

fn rows(list: impl IntoIterator<Item = TrackChoice>) -> ModelRc<TrackChoice> {
    ModelRc::from(Rc::new(VecModel::from(
        list.into_iter().collect::<Vec<_>>(),
    )))
}

fn choice(t: &TrackOption) -> TrackChoice {
    TrackChoice {
        label: t.label.as_str().into(),
        on: t.on,
    }
}

/// The audio and subtitle pickers over a playing Jellyfin video; subtitles
/// start with an "Off" row, so subtitle row `i` is track `i - 1`.
pub fn tracks(ui: &AppWindow, j: &Jellyfin) {
    let off = TrackChoice {
        label: ui.global::<MediaText>().get_subtitles_off(),
        on: !j.subtitles.iter().any(|t| t.on),
    };
    ui.set_video_audio(rows(j.audio.iter().map(choice)));
    ui.set_video_subtitles(if j.subtitles.is_empty() {
        rows([])
    } else {
        rows(std::iter::once(off).chain(j.subtitles.iter().map(choice)))
    });
    TRACKS.with_borrow_mut(|t| *t = (j.audio.clone(), j.subtitles.clone()));
}

fn on(list: &[TrackOption]) -> Option<u32> {
    list.iter().find(|t| t.on).map(|t| t.index)
}

/// The action for a picked row: the other kind of track stays as it is.
fn picked(audio: &[TrackOption], subtitles: &[TrackOption], row: Pick) -> Option<Action> {
    let (audio, subtitle) = match row {
        Pick::Audio(i) => (Some(audio.get(i)?.index), on(subtitles)),
        Pick::Subtitle(0) => (on(audio), None),
        Pick::Subtitle(i) => (on(audio), Some(subtitles.get(i - 1)?.index)),
    };
    Some(Action::JellyfinTracks { audio, subtitle })
}

#[derive(Debug, Clone, Copy)]
enum Pick {
    Audio(usize),
    Subtitle(usize),
}

fn pick(client: &Client, row: Pick) {
    let action = TRACKS.with_borrow(|(a, s)| picked(a, s, row));
    if let Some(action) = action {
        client.act(action);
    }
}

pub fn show(ui: &AppWindow, video: Option<VideoPlayback>) {
    if video.is_some() && !ui.get_video_shown() {
        wake_mirror(ui);
    }
    ui.set_video_shown(video.is_some());
    let v = video.unwrap_or_default();
    ui.set_video_playing(v.playing);
    ui.set_video_elapsed_ms(v.position_ms as f32);
    ui.set_video_total_ms(v.duration_ms.unwrap_or(0.0) as f32);
    crate::media_ui::follow(ui);
}

pub fn mirrored(ui: &AppWindow, mirrored: bool) {
    ui.set_mirrored(mirrored);
    if mirrored {
        ui.set_mirror_shown(false);
    }
}

pub fn mirror_on_screen(ui: &AppWindow) -> bool {
    ui.get_mirrored()
        && !ui.get_video_shown()
        && ui.get_page() == Page::Projection
        && ui.get_phone() == PhoneState::Streaming
}

pub fn wake_mirror(ui: &AppWindow) {
    ui.set_mirror_shown(true);
    ui.set_mirror_idle(0);
}

pub fn leave_mirror(ui: &AppWindow) {
    ui.set_mirror_shown(false);
    crate::choose(ui, Page::Media);
}

pub fn wire(ui: &AppWindow, client: &Client) {
    let weak = ui.as_weak();
    ui.on_mirror_leave({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                leave_mirror(&ui);
            }
        }
    });
    ui.on_video_play_pause({
        let (c, weak) = (client.clone(), weak.clone());
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_video_shown() {
                c.act(Action::VideoPlay {
                    playing: !ui.get_video_playing(),
                });
            } else {
                crate::media_ui::pressed_feedback(&ui, Pressed::Play);
                c.act(Action::PhoneMedia {
                    control: MediaControl::PlayPause,
                });
            }
        }
    });
    ui.on_video_seek({
        let c = client.clone();
        move |share| {
            if let Some(ui) = weak.upgrade() {
                let at = f64::from(ui.get_video_total_ms()) * f64::from(share);
                c.act(Action::VideoSeek {
                    position_ms: at.round() as u32,
                });
            }
        }
    });
    ui.on_video_close({
        let c = client.clone();
        move || c.act(Action::VideoClose)
    });
    ui.on_video_audio_pick({
        let c = client.clone();
        move |i| pick(&c, Pick::Audio(i.max(0) as usize))
    });
    ui.on_video_subtitle_pick({
        let c = client.clone();
        move |i| pick(&c, Pick::Subtitle(i.max(0) as usize))
    });
    ui.on_video_volume_step({
        let c = client.clone();
        move |d| {
            let level = stepped(LEVEL.get(), d);
            LEVEL.set(level);
            c.act(Action::SetConfig {
                patch: serde_json::json!({ "huVolume": level }),
            });
        }
    });
    ui.on_video_gain_pick({
        let c = client.clone();
        move |i| {
            if let Some((_, v)) = VIDEO_VOLUMES.get(i.max(0) as usize) {
                c.act(Action::SetConfig {
                    patch: serde_json::json!({ "videoVolume": v }),
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(index: u32, on: bool) -> TrackOption {
        TrackOption {
            index,
            label: format!("t{index}"),
            on,
        }
    }

    #[test]
    fn the_volume_steps_on_a_grid_and_stops_at_the_ends() {
        assert!((stepped(0.95, 1) - 1.0).abs() < 1e-9);
        assert!((stepped(1.0, 1) - 1.0).abs() < 1e-9);
        assert!(
            (stepped(0.47, -1) - 0.40).abs() < 1e-9,
            "0.47 rounds to 0.45 first"
        );
        assert!((stepped(0.0, -1)).abs() < 1e-9);
    }

    #[test]
    fn a_picked_row_names_both_tracks() {
        let audio = [opt(1, false), opt(2, true)];
        let subs = [opt(4, false), opt(5, true)];
        let act = |row| picked(&audio, &subs, row);
        assert_eq!(
            act(Pick::Audio(0)),
            Some(Action::JellyfinTracks {
                audio: Some(1),
                subtitle: Some(5)
            })
        );
        assert_eq!(
            act(Pick::Subtitle(0)),
            Some(Action::JellyfinTracks {
                audio: Some(2),
                subtitle: None
            }),
            "row 0 is Off"
        );
        assert_eq!(
            act(Pick::Subtitle(1)),
            Some(Action::JellyfinTracks {
                audio: Some(2),
                subtitle: Some(4)
            })
        );
        assert_eq!(act(Pick::Subtitle(3)), None, "a stale row sends nothing");
        assert_eq!(act(Pick::Audio(9)), None);
    }
}
