use std::{sync::Arc, time::Duration};

use tracing::{debug, info, warn};
use uuid::Uuid;
use webrtc::peer_connection::{
    peer_connection_state::RTCPeerConnectionState, sdp::session_description::RTCSessionDescription,
};

use crate::pipeline::{
    rtp::{RtpJitterBufferMode, RtpJitterBufferSharedContext},
    webrtc::{
        WhipInputsState, WhipWhepServerState,
        error::WhipWhepServerError,
        offer_codec_filter::codecs_from_offer,
        peer_connection_recvonly::RecvonlyPeerConnection,
        whip_input::{
            WhipTrackContext, on_track::handle_on_track, state::WhipInputSession,
            video_preferences::video_params_compliant_with_offer,
        },
    },
};

use crate::prelude::*;

pub(crate) async fn create_new_whip_session(
    state: WhipWhepServerState,
    input_ref: Ref<InputId>,
    offer: RTCSessionDescription,
) -> Result<(Arc<str>, RTCSessionDescription), WhipWhepServerError> {
    let inputs = state.inputs.clone();

    let (queue_input, video_preferences, jitter_buffer_size) =
        inputs.get_with(&input_ref, |input| {
            Ok((
                input.queue_input.upgrade(),
                input.video_preferences.clone(),
                input.jitter_buffer_size,
            ))
        })?;
    let Some(queue_input) = queue_input else {
        return Err(WhipWhepServerError::NotFound(format!(
            "Input {input_ref} not found"
        )));
    };

    let offer_codecs = codecs_from_offer(&offer);
    let video_codecs =
        video_params_compliant_with_offer(&state.ctx, &video_preferences, &offer_codecs);

    let peer_connection =
        RecvonlyPeerConnection::new(&state.ctx, &video_codecs, &offer_codecs.opus).await?;

    let session_id: Arc<str> = Arc::from(Uuid::new_v4().to_string());
    end_session_on_failure(&peer_connection, &inputs, &input_ref, &session_id);

    let _video_transceiver = peer_connection.new_video_track(&video_codecs).await?;
    let _audio_transceiver = peer_connection.new_audio_track().await?;

    peer_connection.set_remote_description(offer).await?;

    let answer = peer_connection.create_answer(None).await?;
    peer_connection.set_local_description(answer).await?;

    peer_connection
        .wait_for_ice_candidates(Duration::from_secs(1))
        .await?;

    let answer = peer_connection.local_description().await.ok_or_else(|| {
        WhipWhepServerError::InternalError(
            "Local description is not set, cannot read it".to_string(),
        )
    })?;
    debug!("SDP answer: {}", answer.sdp);

    let weak_pear_connection = peer_connection.downgrade();
    let track_group = inputs.get_mut_with(&input_ref, |input| {
        // It will fail if there is already connected peer connection
        input.maybe_replace_session(WhipInputSession {
            peer_connection,
            session_id: session_id.clone(),
        })?;

        // Without the abort, groups from reconnects would pile up before queue start or while the
        // input is paused, and queueing blocks once there are too many. Done under the same lock
        // as the session change, so concurrent requests can't abort the group of a newer session.
        let track_group = queue_input
            .queue_new_independent_track_group(QueueTrackGroupOffset::Pts(Timestamp::ZERO));
        queue_input.abort_old_track_group();
        Ok(track_group)
    })?;

    if let Some(peer_connection) = weak_pear_connection.upgrade() {
        let input_ref = input_ref.clone();
        let desired_size = match jitter_buffer_size {
            Some(v) => (v, v + Duration::from_millis(80)),
            None => (Duration::from_millis(240), Duration::from_millis(320)),
        };
        let buffer = RtpJitterBufferSharedContext::new(
            &state.ctx,
            RtpJitterBufferMode::RealTime { desired_size },
            state.ctx.queue_ctx.sync_point,
        );

        peer_connection.on_track(move |track_ctx| {
            let ctx = WhipTrackContext::new(track_ctx, &state, &buffer);
            handle_on_track(
                ctx,
                input_ref.clone(),
                video_preferences.clone(),
                &track_group,
            );
        })
    };

    Ok((session_id, answer))
}

/// Closing the connection is the only way to end tracks when the client disappears without a
/// DELETE request, `read_rtp` does not return on its own.
fn end_session_on_failure(
    peer_connection: &RecvonlyPeerConnection,
    inputs: &WhipInputsState,
    input_ref: &Ref<InputId>,
    session_id: &Arc<str>,
) {
    let inputs = inputs.clone();
    let input_ref = input_ref.clone();
    let session_id = session_id.clone();
    peer_connection.on_connection_state_change(move |state| match state {
        // ICE can still recover from this state
        RTCPeerConnectionState::Disconnected => {
            warn!(input_id=%input_ref, ?session_id, "WHIP client disconnected");
        }
        RTCPeerConnectionState::Failed => {
            // Dropping the session closes the connection
            if inputs.take_session(&input_ref, &session_id).is_some() {
                warn!(input_id=%input_ref, ?session_id, "WHIP connection failed, session ended");
            }
        }
        state => info!(input_id=%input_ref, ?session_id, %state, "WHIP connection state changed"),
    });
}
