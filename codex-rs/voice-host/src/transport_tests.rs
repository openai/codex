#[path = "transport_network_tests.rs"]
mod network;

use super::*;
use codex_realtime_webrtc::CallBootstrap;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use webrtc::data_channel::RTCDataChannelState;

struct RemoteEvents(mpsc::Sender<Arc<dyn DataChannel>>, Arc<Notify>);

impl PeerConnectionEventHandler for RemoteEvents {
    fn on_data_channel<'a, 'async_trait>(
        &'a self,
        channel: Arc<dyn DataChannel>,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.0.try_send(channel).unwrap();
        })
    }

    fn on_ice_gathering_state_change<'a, 'async_trait>(
        &'a self,
        state: RTCIceGatheringState,
    ) -> BoxFuture<'async_trait, ()>
    where
        'a: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if state == RTCIceGatheringState::Complete {
                self.1.notify_one();
            }
        })
    }
}

#[tokio::test]
async fn negotiates_real_ordered_channel_over_udp_and_tcp() {
    check_negotiation(Arc::new(crate::transport_runtime::VoiceRuntime::default())).await;
}

#[tokio::test]
async fn negotiates_after_early_packet_loss_and_slow_tcp_connect() {
    check_negotiation(Arc::new(network::DelayedNetwork::default())).await;
}

async fn check_negotiation(runtime: Arc<dyn webrtc::runtime::Runtime>) {
    for (tcp, bootstrap) in [false, true].into_iter().flat_map(|tcp| {
        let live = CallBootstrap::new("fixture-thread", "fixture-model");
        [(tcp, None), (tcp, Some(live))]
    }) {
        timeout(Duration::from_secs(/*secs*/ 30), async {
            let (sender, mut channels) = mpsc::channel(/*buffer*/ 1);
            let gathered = Arc::new(Notify::new());
            let settings = webrtc::peer_connection::SettingEngineBuilder::new()
                .with_lite(/*lite*/ true)
                .build();
            let (media, mut remote_audio) = crate::audio_track::AudioTrack::new().unwrap();
            let builder = PeerConnectionBuilder::new()
                .with_media_engine(media)
                .with_setting_engine(settings)
                .with_handler(Arc::new(RemoteEvents(sender, gathered.clone())));
            let remote = if tcp {
                builder.with_tcp_addrs(vec!["0.0.0.0:0"])
            } else {
                builder.with_udp_addrs(vec!["0.0.0.0:0"])
            }
            .build()
            .await
            .unwrap();
            remote.add_track(remote_audio.track.clone()).await.unwrap();
            let mut local = Transport::with_runtime(runtime.clone()).await.unwrap();
            let offer = RTCSessionDescription::offer(local.offer().await.unwrap()).unwrap();
            remote.set_remote_description(offer).await.unwrap();
            let answer = remote.create_answer(/*options*/ None).await.unwrap();
            remote.set_local_description(answer).await.unwrap();
            gathered.notified().await;
            let mut answer = remote.local_description().await.unwrap().sdp;
            let candidates: Vec<_> = answer
                .lines()
                .filter(|line| line.starts_with("a=candidate:"))
                .map(str::to_owned)
                .collect();
            // Normal generated UDP/TCP answers still connect at the admission boundary.
            assert!(!candidates.is_empty() && candidates.len() <= MAX_REMOTE_CANDIDATES);
            for _ in candidates.len()..MAX_REMOTE_CANDIDATES {
                answer.push_str(&format!("{}\r\n", candidates[0]));
            }
            let expected = bootstrap.as_ref().map(CallBootstrap::event);
            let outcome = local
                .apply_answer_with_bootstrap(answer, bootstrap)
                .await
                .unwrap_or_else(|error| panic!("tcp={tcp}: {error}"));
            assert_eq!(outcome, super::AnswerOutcome::Ready);
            let channel = channels.recv().await.unwrap();
            assert_eq!(
                (
                    channel.label().await.unwrap(),
                    channel.ordered().await.unwrap()
                ),
                ("oai-events".into(), true)
            );
            // The ordered channel delivers every send from apply_answer before this marker.
            let marker = "answer complete";
            local.data_channel.send_text(marker).await.unwrap();
            for event in expected.as_deref().into_iter().chain([marker]) {
                loop {
                    match channel.poll().await {
                        Some(DataChannelEvent::OnOpen) => continue,
                        Some(DataChannelEvent::OnMessage(message)) => {
                            assert_eq!(message.data.as_ref(), event.as_bytes());
                            break;
                        }
                        other => panic!("expected voice event: {other:?}"),
                    }
                }
            }
            let unexpected = remote
                .create_data_channel("unexpected", /*options*/ None)
                .await
                .unwrap();
            loop {
                match unexpected.poll().await {
                    Some(DataChannelEvent::OnClose) => break,
                    Some(
                        DataChannelEvent::OnOpen
                        | DataChannelEvent::OnClosing
                        | DataChannelEvent::OnBufferedAmountLow
                        | DataChannelEvent::OnBufferedAmountHigh,
                    ) => {}
                    event => panic!("unexpected channel did not close: {event:?}"),
                }
            }
            assert_eq!(
                (channel.ready_state().await.unwrap(), *local.ready.borrow()),
                (RTCDataChannelState::Open, true)
            );
            channel.send_text("synthetic sideband event").await.unwrap();
            local.incoming.set_suppressed(/*suppressed*/ false).unwrap();
            let sent = std::time::Instant::now();
            remote_audio
                .send(crate::audio_track::EncodedAudio {
                    data: vec![0xf8, 0xff, 0xfe],
                    at: sent,
                })
                .await
                .unwrap();
            let received = loop {
                if let Some(packet) = local.incoming.take().unwrap() {
                    break packet;
                }
                tokio::time::sleep(Duration::from_millis(/*millis*/ 5)).await;
            };
            assert!(received.at >= sent);
            assert_eq!(
                &received.as_ref()[received.as_ref().len() - 3..],
                &[0xf8, 0xff, 0xfe]
            );
            if !tcp {
                // The first unexpected open above left voice usable. Repeated
                // opens eventually exhaust the lifetime budget for this peer.
                let mut channels = Vec::new();
                for _ in 0..MAX_REMOTE_CHANNELS {
                    channels.push(
                        remote
                            .create_data_channel("unexpected", /*options*/ None)
                            .await
                            .unwrap(),
                    );
                }
            } else {
                channel.close().await.unwrap();
            }
            local.ready.wait_for(|ready| !*ready).await.unwrap();
            // The observer drops its sender after closing the peer.
            assert!(local.ready.changed().await.is_err());
            assert!(
                local
                    .connection
                    .create_offer(/*options*/ None)
                    .await
                    .is_err()
            );
            local.close().await.unwrap();
            assert!(local.ready.has_changed().is_err());
            remote.close().await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn rejects_excess_or_invalid_candidates_before_mutating_peer() {
    let mut peer = Transport::new().await.unwrap();
    let offer = peer.offer().await.unwrap();
    let header = offer
        .lines()
        .filter(|line| !line.starts_with("a=candidate:"))
        .map(|line| format!("{line}\r\n"))
        .collect::<String>();
    for transport in ["udp", "tcp"] {
        let mut answer = header.clone();
        for index in 0..=MAX_REMOTE_CANDIDATES {
            let suffix = if transport == "tcp" {
                " tcptype passive"
            } else {
                ""
            };
            answer.push_str(&format!(
                "a=candidate:{index} 1 {transport} 1 192.0.2.1 9 typ host{suffix}\r\n"
            ));
        }
        assert_eq!(
            peer.apply_answer(answer).await,
            Err("too many voice candidates")
        );
        assert!(peer.connection.remote_description().await.is_none());
    }
    // The budget is global, before duplicate/component/inactive-media filtering.
    let candidate = "a=candidate:duplicate 2 udp 1 192.0.2.1 9 typ host\r\n";
    let answer = format!(
        "{header}{}m=application 0 UDP/DTLS/SCTP webrtc-datachannel\r\na=inactive\r\n{}",
        candidate.repeat(16),
        candidate.repeat(17),
    );
    assert_eq!(
        peer.apply_answer(answer).await,
        Err("too many voice candidates")
    );
    assert!(peer.connection.remote_description().await.is_none());
    let answer = format!("{header}{candidate}a=candidate:synthetic-secret-invalid\r\n");
    assert_eq!(
        peer.apply_answer(answer).await,
        Err("invalid voice candidate")
    );
    assert!(peer.connection.remote_description().await.is_none());
    peer.close().await.unwrap();
}

#[tokio::test]
async fn invalid_answer_is_redacted_and_peer_can_close() {
    let mut peer = Transport::new().await.unwrap();
    peer.offer().await.unwrap();
    assert_eq!(
        peer.apply_answer("synthetic-secret-invalid-sdp".into())
            .await,
        Err("invalid voice answer")
    );
    peer.close().await.unwrap();
}
