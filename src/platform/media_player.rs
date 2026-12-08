use std::time::Duration;

use tokio::time::{interval, timeout, MissedTickBehavior};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};

const PLAYER_APP_ID: &str = "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic";

pub async fn monitor(mut on_title: impl FnMut(Option<String>)) {
    let mut ticks = interval(Duration::from_secs(1));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut manager = None;
    loop {
        ticks.tick().await;
        let snapshot = timeout(Duration::from_secs(3), async {
            if manager.is_none() {
                manager = Some(SessionManager::RequestAsync()?.await?);
            }
            if let Some(manager) = &manager {
                return playing_title(manager).await;
            }
            Ok(None)
        })
        .await;
        match snapshot {
            Ok(Ok(title)) => on_title(title),
            _ => {
                manager = None;
                on_title(None);
            }
        }
    }
}

async fn playing_title(manager: &SessionManager) -> windows::core::Result<Option<String>> {
    for session in playing_sessions(manager)? {
        let title = session
            .TryGetMediaPropertiesAsync()?
            .await?
            .Title()?
            .to_string_lossy();
        if !title.trim().is_empty() {
            return Ok(Some(title));
        }
    }
    Ok(None)
}

fn playing_sessions(manager: &SessionManager) -> windows::core::Result<Vec<Session>> {
    let sessions = manager.GetSessions()?;
    let mut playing = Vec::new();
    for index in 0..sessions.Size()? {
        let session = sessions.GetAt(index)?;
        if session.SourceAppUserModelId()? == PLAYER_APP_ID
            && session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing
        {
            playing.push(session);
        }
    }
    Ok(playing)
}
