//! Headless loopback: a simulated car and a simulated iPhone on 127.0.0.1 with the real proxy between them.
//!
//! The benchmarks are ignored by default:
//! cargo test --release -p catplay_c2a --lib -- --ignored --nocapture --test-threads=1 bench_

use std::{
    alloc::{GlobalAlloc, Layout, System},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::BytesMut;
use catplay_carplay::{
    audio::{
        AudioPlayer, AudioPlayerEvent, AudioRecorder, AudioRecorderControl, AudioRecorderEvent, AudioStreamBasicDescription, RingBuffer,
    },
    carplay_rx::{
        AirPlayReceiverHandleRef, AirPlayReceiverProfile, AirPlayReceiverSink,
        sink::{AirPlayReceiver, AirPlayReceiverHandleImpl, AirPlayServerShared},
    },
    carplay_tx::{
        AirPlayTransmitter, AirPlayTransmitterBootstrap, AirPlayTransmitterBootstrapError, AirPlayTransmitterProxy,
        AirPlayTransmitterProxyRef, TeardownGuard,
    },
    cipher::AirPlayStreamEncryption,
    clock::{MediaClockSession, TimingClient},
    events::CommandPending,
    modes::{
        AirPlayModeState, ChangeModes, ChangeModesResponse, InitialPermanentEntity, Resource, ResourceConstraint, ResourceID,
        ResourceState, ResourceTransferPriority,
    },
    msg::{
        AudioFormat, AudioType, Command, CommandHidSendReport, CommandRequestUI, CommandSetNightMode, CommandType, Display, HidDevice,
        InfoMessageResponse, StreamDescriptionAudio, StreamType,
    },
    rtp::{RtpReceiver, play::RtpSession, record::RtpSessionTx},
    rtsp_frame::{HttpStatus, RtspResponse, RtspResult},
    rtsp_session::RtspReceiver,
    screen::{
        ScreenFrame, ScreenFrameCodec, ScreenFrameHeader, ScreenOpCode,
        rx::{ScreenReceiverSession, ScreenReceiverSink, ScreenReceiverSinkBox},
        tx::{ScreenTransmitProxy, ScreenTransmitSession, ScreenTransmitSink},
    },
    video::{AvccConfig, AvccConfigExtended, EncodedVideoFrame},
};
use catplay_carplay_rx_gadget::PhoneControl;
use catplay_hap::HomekitStorageFile;
use catplay_hid::TouchScreenSingleReport;
use catplay_tokio::{TcpHelper, TcpSession, TcpSink, UdpSession, UdpSocketPeer};
use catplay_util::{AbortOnDropHandle, AsyncShutdown, EventReconciler, EventSleeper, mpsc, spawn, spawn_fork};
use macaddr::MacAddr6;
use tokio::sync::oneshot;

use super::{AppContext, CarManager, CarPlayRxSession, CarTraits, OverlayManager, ScreenProxy, TxAdapter, TxAdapterOp};
use crate::{
    proxy::pcm_proxy::PcmProxyPlayer,
    ui::{KeyLayer, MainView, PhoneDetail, PhoneRow, PhoneRowStatus, RenameView, Screen, Shift, Target, UiState, targets},
};

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn allocations() -> usize {
    ALLOCATIONS.load(Ordering::Relaxed)
}

fn cpu_time() -> Duration {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    Duration::new(ts.tv_sec as _, ts.tv_nsec as _)
}

fn percentiles(name: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let at = |p: usize| samples[(samples.len() - 1) * p / 100];
    println!(
        "{name}: n={} p50={:?} p95={:?} p99={:?} max={:?}",
        samples.len(),
        at(50),
        at(95),
        at(99),
        samples[samples.len() - 1]
    );
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const TOUCH_UUID: &str = "sim-touch";

const AUD: &[u8] = &[0x09, 0x10];
const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f, 0xac, 0x2b, 0x40, 0x28, 0x02, 0xdd];
const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0xb0];

pub(crate) fn config() -> AvccConfigExtended {
    let mut sps_pps = Vec::new();
    for nal in [SPS, PPS] {
        sps_pps.extend_from_slice(&[0, 0, 0, 1]);
        sps_pps.extend_from_slice(nal);
    }
    AvccConfigExtended {
        hevc: false,
        avcc: AvccConfig { nal_size_len: 4, sps_pps },
        video_latency: Duration::from_millis(75),
        width: WIDTH,
        height: HEIGHT,
        respect_timestamps: true,
        view_area: [[0; 8]; 2],
    }
}

fn slice(header: u8, len: usize) -> Vec<u8> {
    // Never contains a start code, like a real slice after emulation prevention.
    std::iter::once(header)
        .chain((1..len).map(|i| (i * 31 % 251) as u8 | 1))
        .collect()
}

fn avcc(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

/// 60 fps screen content: a multi-NAL keyframe every 50 frames and P-frames of varying size between them.
fn payload(index: usize) -> Vec<u8> {
    if index % 50 == 0 {
        avcc(&[AUD, SPS, PPS, &slice(0x65, 40 * 1024)])
    } else {
        avcc(&[AUD, &slice(0x41, 2 * 1024 + index * 977 % (10 * 1024))])
    }
}

/// Lays the frame out as the decoder of the receiver does: header, body and tag next to each other in one buffer.
fn screen_frame(payload: &[u8]) -> ScreenFrame {
    let mut backing = BytesMut::zeroed(ScreenFrameHeader::size() + payload.len() + 16);
    let header_buf = backing.split_to(ScreenFrameHeader::size());
    let mut data = backing.split_to(payload.len());
    data.copy_from_slice(payload);
    let header = ScreenFrameHeader {
        opcode: ScreenOpCode::VideoFrame,
        body_size: payload.len() as _,
        ..Default::default()
    };
    ScreenFrame::with_buffers_chacha(header, data, header_buf, backing)
}

/// What an iPhone's encoder hands to the transmitter.
pub(crate) fn encoded_frame(index: usize) -> EncodedVideoFrame {
    let clock = MediaClockSession::new();
    let mut frame = screen_frame(&payload(index))
        .video_decode(&config(), &clock)
        .unwrap()
        .unwrap();
    frame.is_keyframe = Some(index % 50 == 0);
    frame
}

/// Takes frames right before encryption.
#[derive(Default, Clone)]
struct CaptureSink {
    frames: Arc<Mutex<Vec<ScreenFrame>>>,
    count: Arc<AtomicUsize>,
}

impl TcpSink<ScreenTransmitSession> for CaptureSink {
    fn codec_mut(&mut self) -> &mut ScreenFrameCodec {
        unimplemented!()
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn write(&mut self, _item: ScreenFrame) -> RtspResult<()> {
        Ok(())
    }
    fn write_composite(&mut self, item: ScreenFrame) -> RtspResult<()> {
        self.frames.lock().unwrap().push(item);
        self.count.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

struct NullSink;

impl TcpSink<ScreenReceiverSession> for NullSink {
    fn codec_mut(&mut self) -> &mut ScreenFrameCodec {
        unimplemented!()
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn write(&mut self, _item: ScreenFrame) -> RtspResult<()> {
        Ok(())
    }
    fn write_composite(&mut self, _item: ScreenFrame) -> RtspResult<()> {
        Ok(())
    }
}

fn overlay(width: u32, height: u32) -> OverlayManager {
    let car = CarTraits {
        width,
        height,
        ..Default::default()
    };
    OverlayManager::new(AppContext::default(), car, 60, 160.0, &[], true)
}

fn detached_handle() -> AirPlayReceiverHandleRef {
    Arc::new(AirPlayReceiverHandleImpl::new(
        None,
        TimingClient::new().1,
        mpsc::unbounded().0,
        "sim",
        true,
        mpsc::channel(1).0,
    ))
}

fn screen_transmit() -> (ScreenTransmitSession, ScreenTransmitProxy) {
    ScreenTransmitSession::new(
        AirPlayStreamEncryption::None,
        1,
        Box::new(MediaClockSession::new()),
        ScreenTransmitSession::DEFAULT_MAX_PENDING_FRAMES,
        ScreenTransmitSession::DEFAULT_KEEP_ALIVE,
        false,
        Duration::from_millis(25),
    )
}

/// iPhone screen session -> ScreenProxy -> OverlayManager -> ScreenTransmitProxy -> car screen session, without sockets or crypto.
struct Pipeline {
    rx: ScreenReceiverSession,
    captured: CaptureSink,
    _tasks: [AbortOnDropHandle<()>; 2],
}

impl Pipeline {
    /// A pipeline that has already shown its first keyframe.
    async fn new() -> Self {
        let mut pipeline = Self::unopened(Duration::ZERO).await;
        // A bare IDR opens the stream even where a keyframe behind an AUD is not recognised.
        pipeline
            .push(screen_frame(&avcc(&[&slice(0x65, 1024)])))
            .await;
        pipeline.wait_captured(1).await;
        pipeline
    }

    /// The car takes what is queued once per `car_period`, or at once if it is zero.
    async fn unopened(car_period: Duration) -> Self {
        let handle = detached_handle();
        let (proxy, channel) = ScreenProxy::new(handle.clone());
        let (mut session, car_screen) = screen_transmit();

        let mut overlay = overlay(WIDTH, HEIGHT);
        overlay.set_iphone_peer(Some(handle));
        overlay.set_iphone_peer_screen(Some(channel));
        overlay.set_car_peer(TeardownGuard::noop(car_screen));

        let captured = CaptureSink::default();
        captured.frames.lock().unwrap().reserve(4096);
        let mut sink = captured.clone();
        let tasks = [
            spawn(async move {
                loop {
                    overlay.reconcile().await;
                    overlay.sleep().await;
                }
            }),
            spawn(async move {
                loop {
                    session.reconcile(&mut sink).await.unwrap();
                    match car_period.is_zero() {
                        true => drop(session.sleep().await),
                        false => tokio::time::sleep(car_period).await,
                    }
                }
            }),
        ];

        let mut rx = ScreenReceiverSession::new(
            AirPlayStreamEncryption::None,
            1,
            Duration::from_millis(75),
            Box::new(proxy),
            Box::new(MediaClockSession::new()),
        );
        rx.on_msg(&mut NullSink, ScreenFrame::config(&config()))
            .await
            .unwrap();

        Self {
            rx,
            captured,
            _tasks: tasks,
        }
    }

    async fn push(&mut self, frame: ScreenFrame) {
        self.rx.on_msg(&mut NullSink, frame).await.unwrap();
    }

    async fn wait_captured(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.captured.count.load(Ordering::Acquire) < count {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("frames were lost");
    }
}

#[tokio::test]
async fn pipeline_forwards_every_frame_unchanged() {
    let mut pipeline = Pipeline::new().await;
    for i in 0..120 {
        pipeline.push(screen_frame(&payload(i))).await;
    }
    pipeline.wait_captured(121).await;

    let frames = pipeline.captured.frames.lock().unwrap();
    for i in 0..120 {
        assert_eq!(frames[i + 1].data, payload(i), "frame {i}");
    }
}

#[tokio::test]
async fn stream_opens_with_a_keyframe_behind_other_nals() {
    let mut pipeline = Pipeline::unopened(Duration::ZERO).await;
    for i in 0..3 {
        pipeline.push(screen_frame(&payload(i))).await;
    }
    pipeline.wait_captured(3).await;
}

#[tokio::test]
async fn slow_car_gets_every_frame_in_order() {
    let mut pipeline = Pipeline::unopened(Duration::from_millis(20)).await;
    pipeline
        .push(screen_frame(&avcc(&[&slice(0x65, 1024)])))
        .await;
    for i in 0..100 {
        pipeline.push(screen_frame(&payload(i))).await;
    }
    pipeline.wait_captured(101).await;

    let frames = pipeline.captured.frames.lock().unwrap();
    for i in 0..100 {
        assert_eq!(frames[i + 1].data, payload(i), "frame {i}");
    }
}

#[tokio::test]
async fn car_resumes_with_a_keyframe_after_being_blocked() {
    let mut pipeline = Pipeline::unopened(Duration::from_millis(700)).await;
    pipeline
        .push(screen_frame(&avcc(&[&slice(0x65, 1024)])))
        .await;
    // More than fits into the car's queue, so some are left out before it goes on.
    for i in (1..=16).chain([50, 51]) {
        pipeline.push(screen_frame(&payload(i))).await;
    }
    let shown = || -> Vec<_> {
        let frames = pipeline.captured.frames.lock().unwrap();
        frames[1..]
            .iter()
            .map(|frame| frame.data.to_vec())
            .collect()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while shown().last() != Some(&payload(51)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("video did not go on");

    let shown = shown();
    let before_gap = shown.len() - 2;
    assert!((8..16).contains(&before_gap), "{before_gap} frames before the gap");
    let expected: Vec<_> = (1..=before_gap).chain([50, 51]).map(payload).collect();
    assert!(shown == expected, "frames in between are missing or out of order");
}

/// The car's queue is full and stays full. Drawing the overlay must not wait for it.
#[tokio::test]
async fn overlay_does_not_wait_for_a_full_car_queue() {
    let (_session, mut car_screen) = screen_transmit();
    while !car_screen.is_full() {
        car_screen.push_frame(encoded_frame(0)).await.unwrap();
    }
    let mut overlay = overlay(800, 480);
    overlay.set_car_peer(TeardownGuard::noop(car_screen));

    let end = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < end {
        tokio::time::timeout(Duration::from_millis(300), overlay.reconcile())
            .await
            .expect("overlay waited for the car");
        overlay.sleep().await;
    }
}

#[tokio::test]
#[ignore = "benchmark"]
async fn bench_video_pipeline() {
    const FRAMES: usize = 1000;
    const ROUNDS: usize = 9;

    let bytes: usize = (0..FRAMES).map(|i| payload(i).len()).sum();
    println!("video: {FRAMES} frames, {} KiB, median of {ROUNDS} rounds", bytes / 1024);

    let mut rounds = Vec::new();
    for _ in 0..ROUNDS {
        let mut pipeline = Pipeline::new().await;
        let frames: Vec<_> = (0..FRAMES).map(|i| screen_frame(&payload(i))).collect();
        let (allocs, cpu, start) = (allocations(), cpu_time(), Instant::now());
        for frame in frames {
            pipeline.push(frame).await;
        }
        pipeline.wait_captured(FRAMES + 1).await;
        rounds.push((start.elapsed(), cpu_time() - cpu, allocations() - allocs));
    }
    rounds.sort();
    let (wall, cpu, allocs) = rounds[ROUNDS / 2];
    println!(
        "video throughput: total={:.3}ms per_frame={:.3}us cpu_per_frame={:.3}us allocs_per_frame={:.2}",
        wall.as_secs_f64() * 1e3,
        wall.as_secs_f64() * 1e6 / FRAMES as f64,
        cpu.as_secs_f64() * 1e6 / FRAMES as f64,
        allocs as f64 / FRAMES as f64
    );

    let mut pipeline = Pipeline::new().await;
    let mut latency = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let frame = screen_frame(&payload(i));
        let start = Instant::now();
        pipeline.push(frame).await;
        pipeline.wait_captured(i + 2).await;
        latency.push(start.elapsed());
    }
    percentiles("video latency (one frame at a time)", latency);
}

const AUDIO_FORMAT: AudioFormat = AudioFormat::PCM_48000_STEREO;
const PACKET_FRAMES: usize = 352;
const PACKET_SAMPLES: usize = PACKET_FRAMES * 2;

fn pcm() -> AudioStreamBasicDescription {
    AudioStreamBasicDescription::try_from(AUDIO_FORMAT).unwrap()
}

#[tokio::test]
#[ignore = "benchmark"]
async fn bench_audio_pcm_proxy() {
    const PACKETS: usize = 200_000;
    let (mut player, mut recorder) = PcmProxyPlayer::pair();
    let (mut input, source) = RingBuffer::<i16>::spsc(48_000);
    let (destination, mut output) = RingBuffer::<i16>::spsc(PACKET_SAMPLES * 50);
    player.init(source, pcm()).unwrap();
    recorder
        .init(destination, pcm(), AudioRecorderControl::default())
        .unwrap();
    recorder.on_event(AudioRecorderEvent::Start);
    player.on_event(AudioPlayerEvent::Start);

    let samples = vec![7i16; PACKET_SAMPLES];
    let mut out = vec![0i16; PACKET_SAMPLES];
    let mut yields = 0usize;
    let (allocs, start) = (allocations(), Instant::now());
    for _ in 0..PACKETS {
        input.write(&samples);
        player.on_event(AudioPlayerEvent::AddedDataToRing);
        while output.stat().readable < PACKET_SAMPLES {
            yields += 1;
            tokio::task::yield_now().await;
        }
        output.read(&mut out).unwrap();
        recorder.on_event(AudioRecorderEvent::DrainedDataFromRing);
    }
    let elapsed = start.elapsed();
    assert_eq!(out, samples);
    println!(
        "audio pcm proxy: packets={PACKETS} total={:.3}ms per_packet={:.3}us allocs_per_packet={:.2} task_switches_per_packet={:.2}",
        elapsed.as_secs_f64() * 1e3,
        elapsed.as_secs_f64() * 1e6 / PACKETS as f64,
        (allocations() - allocs) as f64 / PACKETS as f64,
        yields as f64 / PACKETS as f64
    );
}

/// Records when each RTP packet leaves for the car.
#[derive(Default)]
struct RtpPeer(Mutex<Vec<Instant>>);

impl<S: UdpSession> UdpSocketPeer<S> for RtpPeer {
    fn send(&self, _data: &[u8]) -> Result<(), S::Error> {
        Ok(())
    }
    fn send_multiple(&self, data: &[&[u8]]) -> Result<usize, S::Error> {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(now, data.len()));
        Ok(data.len())
    }
}

/// Real-time audio through RtpSession -> PcmProxy -> RtpSessionTx.
#[tokio::test]
#[ignore = "benchmark"]
async fn bench_audio_rtp() {
    const PACKETS: usize = 600;
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let desc = StreamDescriptionAudio::new(
        0,
        Duration::from_millis(32),
        StreamType::MainAudio,
        AUDIO_FORMAT,
        AudioType::Media,
        None,
        None,
        false,
        false,
        true,
    );
    let (player, recorder) = PcmProxyPlayer::pair();
    let mut tx = RtpSessionTx::new(
        AirPlayStreamEncryption::None,
        0,
        StreamType::MainAudio,
        32,
        RtpReceiver::init_codec_record(&desc).unwrap(),
        Box::new(recorder),
        false,
    )
    .unwrap();
    let mut rx = RtpSession::new(
        AirPlayStreamEncryption::None,
        0,
        Duration::from_millis(32),
        RtpReceiver::init_codec(&desc).unwrap(),
        Box::new(player),
        true,
    )
    .unwrap();

    let peer = Arc::new(RtpPeer::default());
    peer.0.lock().unwrap().reserve(PACKETS * 2);
    let tx_peer = peer.clone();
    let _task = spawn(async move {
        tx.on_connect(addr, tx_peer.as_ref()).unwrap();
        loop {
            tx.reconcile(Some(tx_peer.as_ref())).unwrap();
            tx.sleep().await;
        }
    });

    let mut packets: Vec<Vec<u8>> = (0..PACKETS)
        .map(|i| {
            let mut packet = vec![0x80, 0x60];
            packet.extend_from_slice(&(i as u16).to_be_bytes());
            packet.extend_from_slice(&((i * PACKET_FRAMES) as u32).to_be_bytes());
            packet.extend_from_slice(&[0; 4]);
            packet.resize(12 + PACKET_SAMPLES * 2, 1);
            packet
        })
        .collect();

    let period = Duration::from_nanos(PACKET_FRAMES as u64 * 1_000_000_000 / 48_000);
    let mut arrivals = Vec::with_capacity(PACKETS);
    let (allocs, cpu, start) = (allocations(), cpu_time(), Instant::now());
    for (i, packet) in packets.iter_mut().enumerate() {
        tokio::time::sleep_until((start + period * i as u32).into()).await;
        arrivals.push(Instant::now());
        rx.on_datagram(packet, addr, &RtpPeer::default()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (cpu, allocs) = (cpu_time() - cpu, allocations() - allocs);

    let sent = peer.0.lock().unwrap();
    assert_eq!(sent.len(), PACKETS);
    println!(
        "audio rtp: packets={PACKETS} cpu_per_packet={:.3}us allocs_per_packet={:.2}",
        cpu.as_secs_f64() * 1e6 / PACKETS as f64,
        allocs as f64 / PACKETS as f64
    );
    percentiles(
        "audio rtp latency (includes the 32 ms start delay)",
        arrivals
            .iter()
            .zip(sent.iter())
            .map(|(a, s)| *s - *a)
            .collect(),
    );
}

/// The car: shows frames, optionally slowly, and gives access to its command channel.
#[derive(Default, Clone)]
pub(crate) struct SimCar {
    pub handle: Arc<Mutex<Option<AirPlayReceiverHandleRef>>>,
    pub frames: Arc<AtomicUsize>,
    pub modes: Arc<Mutex<Option<AirPlayModeState>>>,
    pub frame_time: Duration,
    pub without_display: bool,
    /// Those that came from the dongle
    pub commands: Arc<Mutex<Vec<Command>>>,
    /// Never answers when it is asked to show its own menu.
    pub ignores_menu_requests: bool,
}

impl SimCar {
    pub fn handle(&self) -> AirPlayReceiverHandleRef {
        self.handle
            .lock()
            .unwrap()
            .clone()
            .expect("car session not started")
    }
}

#[async_trait]
impl AirPlayReceiverSink for SimCar {
    fn init(&mut self, session: AirPlayReceiverHandleRef) -> RtspResult<()> {
        self.handle.lock().unwrap().replace(session);
        Ok(())
    }

    /// The iPhone owns the screen from the start, so the proxy never has to negotiate for it.
    fn init_modes(&mut self) -> ChangeModes {
        ChangeModes {
            app_states: vec![],
            resources: vec![Resource::untake(ResourceID::MainScreen), Resource::untake(ResourceID::MainAudio)],
            reason_str: "initial".into(),
            initial_permanent_entity: vec![
                InitialPermanentEntity::controller(ResourceID::MainScreen),
                InitialPermanentEntity::controller(ResourceID::MainAudio),
            ],
        }
    }

    async fn on_info(&mut self, info: &mut InfoMessageResponse) {
        if !self.without_display {
            info.displays.push(Display {
                uuid: "sim-display".into(),
                width_pixels: WIDTH,
                height_pixels: HEIGHT,
                max_fps: Some(60),
                ..Default::default()
            });
        }
        info.hid_devices.push(HidDevice {
            uuid: TOUCH_UUID.into(),
            display_uuid: "sim-display".into(),
            hid_descriptor: TouchScreenSingleReport::descriptor(WIDTH as _, HEIGHT as _).into(),
            ..Default::default()
        });
    }

    async fn on_modes(&mut self, modes: &AirPlayModeState) {
        self.modes.lock().unwrap().replace(*modes);
    }

    async fn on_command_raw(&mut self, command: &Command) -> RtspResult<RtspResponse> {
        self.commands.lock().unwrap().push(command.clone());
        if self.ignores_menu_requests && command.get_type() == CommandType::RequestUI {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        Ok(RtspResponse::new(None, HttpStatus::Ok))
    }

    async fn open_screen(&mut self, _latency: Duration) -> RtspResult<ScreenReceiverSinkBox> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl ScreenReceiverSink for SimCar {
    async fn init(&mut self) -> RtspResult<()> {
        Ok(())
    }

    async fn process_frame(&mut self, _frame: EncodedVideoFrame) -> RtspResult<()> {
        if !self.frame_time.is_zero() {
            tokio::time::sleep(self.frame_time).await;
        }
        self.frames.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl AsyncShutdown for SimCar {}
impl EventSleeper for SimCar {}
impl EventReconciler for SimCar {
    type Error = catplay_carplay::rtsp_frame::RtspError;
}

type RtspHelper = TcpHelper<RtspReceiver<AirPlayReceiver>>;

pub(super) fn listen(sink: impl AirPlayReceiverSink) -> (RtspHelper, SocketAddr) {
    listen_shared(sink, AirPlayServerShared::new())
}

/// Only one of those that share this can have a session.
fn listen_shared(sink: impl AirPlayReceiverSink, shared: AirPlayServerShared) -> (RtspHelper, SocketAddr) {
    let receiver = AirPlayReceiver::new(
        "sim",
        MacAddr6::default(),
        HomekitStorageFile::memory(),
        None,
        shared,
        Box::new(sink),
        AirPlayReceiverProfile::CarPlay,
    );
    TcpHelper::accept_timeout(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        Duration::ZERO,
        RtspReceiver::new(receiver),
    )
    .unwrap()
}

pub(super) async fn connect(peer_ip: SocketAddr) -> AirPlayTransmitterProxyRef {
    connect_raw(peer_ip).await.unwrap()
}

async fn connect_raw(peer_ip: SocketAddr) -> Result<AirPlayTransmitterProxyRef, AirPlayTransmitterBootstrapError> {
    AirPlayTransmitterProxy::connect(AirPlayTransmitterBootstrap {
        homekit: HomekitStorageFile::memory(),
        peer_ip,
        controller_features: vec![],
        remote_homekit_id: None,
    })
    .await
}

/// The dongle's connection to a car that is listening on loopback.
pub(crate) async fn connect_car(car: SimCar) -> (RtspHelper, TeardownGuard<AirPlayTransmitterProxyRef>) {
    let (helper, addr) = listen(car);
    (helper, TeardownGuard::noop(connect(addr).await))
}

pub(crate) struct Sim {
    pub car: SimCar,
    pub phone: AirPlayTransmitterProxyRef,
    keyframe_wanted: Arc<AtomicBool>,
    /// What the iPhone's session reports to the car's
    ops: mpsc::UnboundedSender<TxAdapterOp>,
    /// Holds the iPhone's session
    shared: AirPlayServerShared,
    /// Resolves once the dongle's car session is over.
    pub car_session_ended: oneshot::Receiver<()>,
    _car: RtspHelper,
}

impl Sim {
    /// The dongle runs on its own thread, as it would next to a real car and iPhone.
    pub async fn start(car: SimCar, prepare: impl FnOnce(&mut CarManager) + Send + 'static) -> Self {
        let (car_helper, car_addr) = listen(car.clone());
        let (ready_tx, ready_rx) = oneshot::channel();
        let (ended_tx, car_session_ended) = oneshot::channel();
        let (op_tx, op_rx) = mpsc::unbounded();
        let ops = op_tx.clone();
        let shared = AirPlayServerShared::new();
        let dongle_shared = shared.clone();
        spawn_fork("sim_dongle", move || {
            spawn(async move {
                let context = AppContext::default();
                let phones = context.phones.clone();
                let mut manager = CarManager::new(TeardownGuard::noop(connect(car_addr).await), op_rx, context)
                    .await
                    .unwrap();
                prepare(&mut manager);
                let session = CarPlayRxSession::new(TxAdapter::new(op_tx)).with_phone_control(phones);
                let (mut iphone, addr) = listen_shared(session, dongle_shared);
                let _ = ready_tx.send(addr);
                // Forgets the session once the iPhone is gone, as the server of the real dongle does
                let _iphone = spawn(async move {
                    while iphone.reconcile().await.is_ok() {
                        iphone.sleep().await;
                    }
                });
                manager.worker().await;
                let _ = ended_tx.send(());
            })
            .detach();
        });
        let phone = connect(ready_rx.await.unwrap()).await;
        phone.record().await.unwrap();
        Self {
            car,
            phone,
            keyframe_wanted: Default::default(),
            ops,
            shared,
            car_session_ended,
            _car: car_helper,
        }
    }

    pub fn touch(&self, index: usize) {
        // Taps are never merged, so every report must arrive.
        self.touch_at(index % 2 == 0, index as u16, 0);
    }

    fn touch_at(&self, down: bool, x: u16, y: u16) {
        self.car
            .handle()
            .send_command_and_forget(Command::HidSendReport(CommandHidSendReport {
                uuid: TOUCH_UUID.into(),
                hid_report: TouchScreenSingleReport::new(down, x, y).to_bytes().into(),
                timestamp: None,
            }));
    }

    async fn tap(&self, (x, y): (u16, u16)) {
        self.touch_at(true, x, y);
        self.touch_at(false, x, y);
        // The car sends touches without waiting for an answer
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    /// The user taps CatPlay's icon on the iPhone.
    async fn tap_icon(&self) {
        let request = Command::RequestUI(CommandRequestUI { url: None });
        let response = self
            .phone
            .send_command_noresp(&request, Duration::from_secs(5))
            .unwrap()
            .await
            .unwrap();
        assert_eq!(response.status, HttpStatus::Ok);
        // Taps are ignored until the user can have seen the app
        tokio::time::sleep(Duration::from_millis(450)).await;
    }

    /// Waits for the next command the dongle has passed on.
    pub async fn next_command(&self) -> CommandPending {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match self.phone.pop_command().await {
                    // Sent whenever an iPhone connects
                    Some(mut cmd) if matches!(cmd.command(), Command::ForceKeyFrame(_)) => cmd.respond_ok(),
                    Some(cmd) => return cmd,
                    None => {}
                }
            }
        })
        .await
        .expect("no command reached the iPhone")
    }

    /// Answers every command and notes when the touches among them arrived.
    pub fn record_touches(&self) -> (AbortOnDropHandle<()>, Arc<Mutex<Vec<Instant>>>) {
        let phone = self.phone.clone();
        let received = Arc::new(Mutex::new(Vec::new()));
        let times = received.clone();
        let keyframe_wanted = self.keyframe_wanted.clone();
        let task = spawn(async move {
            loop {
                let Some(mut cmd) = phone.pop_command().await else {
                    continue;
                };
                match cmd.command() {
                    Command::HidSendReport(_) => times.lock().unwrap().push(Instant::now()),
                    Command::ForceKeyFrame(_) => keyframe_wanted.store(true, Ordering::Relaxed),
                    _ => {}
                }
                cmd.respond_ok();
            }
        });
        (task, received)
    }

    /// Streams 60 fps video until dropped.
    pub async fn stream_video(&self) -> (AbortOnDropHandle<()>, Arc<AtomicUsize>) {
        let mut screen = self
            .phone
            .setup_screen(Duration::from_millis(75))
            .await
            .unwrap();
        let pushed = Arc::new(AtomicUsize::new(0));
        let count = pushed.clone();
        let keyframe_wanted = self.keyframe_wanted.clone();
        keyframe_wanted.store(true, Ordering::Relaxed);
        let task = spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_micros(16_667));
            for index in 1.. {
                tick.tick().await;
                let frame = match keyframe_wanted.swap(false, Ordering::Relaxed) {
                    // A bare IDR is recognised even where a keyframe behind an AUD is not.
                    true => screen_frame(&avcc(&[&slice(0x65, 20 * 1024)]))
                        .video_decode(&config(), &MediaClockSession::new())
                        .unwrap()
                        .unwrap(),
                    false => encoded_frame(index),
                };
                if screen.push_frame(frame).await.is_err() {
                    return;
                }
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        (task, pushed)
    }
}

/// A car screen whose queue is only emptied once per period, however fast frames arrive.
pub(crate) fn slow_car_screen(period: Duration) -> (ScreenTransmitProxy, AbortOnDropHandle<()>, Arc<AtomicUsize>) {
    let (mut session, proxy) = screen_transmit();
    let mut sink = CaptureSink::default();
    let shown = sink.count.clone();
    let task = spawn(async move {
        loop {
            tokio::time::sleep(period).await;
            session.reconcile(&mut sink).await.unwrap();
            sink.frames.lock().unwrap().clear();
        }
    });
    (proxy, task, shown)
}

async fn measure_touches(name: &str, sim: &Sim, shown: &AtomicUsize, touches: usize) {
    let (_answers, received) = sim.record_touches();
    let (_video, pushed) = sim.stream_video().await;
    // Let the backlog build up first.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut sent = Vec::new();
    for i in 0..touches {
        sent.push(Instant::now());
        sim.touch(i);
        tokio::time::sleep(Duration::from_millis(9)).await;
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while received.lock().unwrap().len() < touches {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("touches were lost");
    let received = received.lock().unwrap();
    let (pushed, shown) = (pushed.load(Ordering::Relaxed), shown.load(Ordering::Relaxed));
    println!("{name}: iPhone sent {pushed} frames, car got {shown}");
    assert!(shown > 50, "video did not reach the car");
    percentiles(
        name,
        sent.iter()
            .zip(received.iter())
            .map(|(s, r)| *r - *s)
            .collect(),
    );
}

#[tokio::test]
#[ignore = "benchmark"]
async fn bench_hid_no_backpressure() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    measure_touches("touch latency, car keeps up", &sim, &sim.car.frames, 400).await;
}

#[tokio::test]
#[ignore = "benchmark"]
async fn bench_hid_slow_car_socket() {
    let car = SimCar {
        frame_time: Duration::from_millis(50),
        ..Default::default()
    };
    let sim = Sim::start(car, |_| {}).await;
    measure_touches("touch latency, car shows 20 of 60 fps", &sim, &sim.car.frames, 400).await;
}

#[tokio::test]
#[ignore = "benchmark"]
async fn bench_hid_full_car_queue() {
    // At most 8 or 9 frames per 250 ms get out, while the iPhone sends 15.
    let (screen, _drain, shown) = slow_car_screen(Duration::from_millis(250));
    let sim = Sim::start(SimCar::default(), move |manager| {
        manager.set_car_screen(TeardownGuard::noop(screen));
    })
    .await;
    measure_touches("touch latency, car screen queue full", &sim, &shown, 400).await;
}

/// Nothing is ever taken from the car's screen queue, while the iPhone keeps sending video.
#[tokio::test]
async fn blocked_car_screen_does_not_hold_back_touches_or_modes() {
    let (_session, screen) = screen_transmit();
    let sim = Sim::start(SimCar::default(), move |manager| {
        manager.set_car_screen(TeardownGuard::noop(screen));
    })
    .await;
    let (_video, _) = sim.stream_video().await;
    let (_answers, received) = sim.record_touches();
    tokio::time::sleep(Duration::from_millis(1200)).await;

    for i in 0..60 {
        sim.touch(i);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let modes = sim
        .car
        .handle()
        .send_command(Command::ChangeModes(car_takes_audio()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), modes)
        .await
        .expect("changeModes waited for the car screen")
        .unwrap();
    assert_eq!(received.lock().unwrap().len(), 60);
}

fn car_takes_audio() -> ChangeModes {
    ChangeModes {
        app_states: vec![],
        resources: vec![Resource::take(
            ResourceID::MainAudio,
            ResourceTransferPriority::UserInitiated,
            ResourceConstraint::UserInitiated,
            ResourceConstraint::Anytime,
        )],
        reason_str: "radio".into(),
        initial_permanent_entity: vec![],
    }
}

#[tokio::test]
async fn iphone_leaving_with_commands_inflight_keeps_the_car_session() {
    let mut sim = Sim::start(SimCar::default(), |_| {}).await;
    let car = sim.car.handle();
    let night_mode = || Command::SetNightMode(CommandSetNightMode { night_mode: true });

    let modes = car
        .send_command(Command::ChangeModes(car_takes_audio()))
        .unwrap();
    let others = [car.send_command(night_mode()).unwrap(), car.send_command(night_mode()).unwrap()];
    let _unanswered = [sim.next_command().await, sim.next_command().await, sim.next_command().await];
    // Sent directly, so that it can't arrive after the commands have already failed
    let handle = sim.shared.borrow().unwrap();
    sim.ops
        .unbounded_send(TxAdapterOp::IphoneDisconnected { handle })
        .unwrap();

    let modes = tokio::time::timeout(Duration::from_secs(5), modes)
        .await
        .expect("changeModes was never answered")
        .unwrap();
    assert_eq!(modes.ok_payload::<ChangeModesResponse>().unwrap().status, 2);
    for response in others {
        let response = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .expect("setNightMode was never answered")
            .unwrap();
        assert_eq!(response.status, HttpStatus::Ok);
    }

    // The car's session still works, now without an iPhone
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        sim.car_session_ended
            .try_recv()
            .is_err_and(|err| err == oneshot::error::TryRecvError::Empty)
    );
    let response = car.send_command(night_mode()).unwrap().await.unwrap();
    assert_eq!(response.status, HttpStatus::Ok);
}

#[tokio::test]
async fn change_modes_without_a_usable_answer_does_not_hold_back_modes() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let response = sim
        .car
        .handle()
        .send_command(Command::ChangeModes(car_takes_audio()))
        .unwrap();
    sim.next_command().await.respond_err();
    assert_eq!(response.await.unwrap().status, HttpStatus::InternalServerError);

    let accessory_has_audio = AirPlayModeState {
        main_audio: ResourceState::AccessoryHas,
        ..Default::default()
    };
    sim.phone.assert_modes(accessory_has_audio).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !sim
            .car
            .modes
            .lock()
            .unwrap()
            .is_some_and(|modes| modes.main_audio == ResourceState::AccessoryHas)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the iPhone's modes never reached the car");
}

/// Where the buttons of CatPlay's app are on the simulated car's screen, which is for left-hand drive.
const CAR_PLAY_BUTTON: (u16, u16) = (141, 63);
const CAR_MENU_BUTTON: (u16, u16) = (362, 63);

#[tokio::test]
async fn catplay_opens_on_top_of_carplay_and_keeps_its_touches() {
    let (screen, _drain, shown) = slow_car_screen(Duration::from_millis(5));
    let sim = Sim::start(SimCar::default(), move |manager| {
        manager.set_car_screen(TeardownGuard::noop(screen));
    })
    .await;
    let (_answers, received) = sim.record_touches();
    let (_video, _) = sim.stream_video().await;
    let touches = || std::mem::take(&mut *received.lock().unwrap()).len();
    let frames = async || {
        let before = shown.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(500)).await;
        shown.load(Ordering::Relaxed) - before
    };

    tokio::time::sleep(Duration::from_millis(500)).await;
    sim.tap((600, 300)).await;
    assert_eq!(touches(), 2, "CarPlay has the screen");
    assert!(frames().await > 15);

    sim.tap_icon().await;
    sim.tap((1270, 710)).await;
    assert_eq!(touches(), 0, "touches went through to the iPhone");
    let app_frames = frames().await;
    assert!(app_frames <= 4, "{app_frames} frames although the picture stands still");

    sim.keyframe_wanted.store(false, Ordering::Relaxed);
    sim.tap(CAR_PLAY_BUTTON).await;
    assert_eq!(touches(), 0);
    assert!(frames().await > 15, "the iPhone's video did not go on");
    sim.tap((600, 300)).await;
    assert_eq!(touches(), 2);

    let commands = sim.car.commands.lock().unwrap();
    assert!(
        commands
            .iter()
            .all(|command| command.get_type() != CommandType::RequestUI),
        "the car was bothered"
    );
}

/// The middle of a button on the simulated car's screen
fn button(screen: Screen, wanted: Target) -> (u16, u16) {
    let state = UiState {
        night: true,
        right_hand_drive: false,
        pressed: None,
        tick: 0,
        screen,
    };
    let (_, rect) = targets(&state, 1280, 720)
        .into_iter()
        .find(|(target, _)| *target == wanted)
        .unwrap();
    ((rect.x + rect.w / 2.0) as u16, (rect.y + rect.h / 2.0) as u16)
}

/// There is no BlueZ here, so this is also what happens when it fails.
#[tokio::test]
async fn connected_iphone_is_renamed_while_carplay_goes_on() {
    let (screen, _drain, shown) = slow_car_screen(Duration::from_millis(5));
    let sim = Sim::start(SimCar::default(), move |manager| {
        manager.set_car_screen(TeardownGuard::noop(screen));
    })
    .await;
    let (_answers, received) = sim.record_touches();
    let (_video, _) = sim.stream_video().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let main = Screen::Main(MainView {
        car_menu: "Car Menu".into(),
        connected: Some("iPhone".into()),
        phones: vec![PhoneRow {
            mac: SIM_PHONE,
            name: "iPhone".into(),
            status: PhoneRowStatus::Connected,
        }],
        page: 0,
        pages: 1,
    });
    let detail = Screen::PhoneDetail(PhoneDetail {
        name: "iPhone".into(),
        bluetooth_name: None,
    });
    let keyboard = |layer| {
        Screen::RenamePhone(RenameView {
            text: "W".into(),
            bluetooth_name: None,
            layer,
            shift: Shift::Off,
        })
    };
    sim.tap_icon().await;
    let steps = [
        (main, Target::PhoneInfo(SIM_PHONE)),
        (detail.clone(), Target::RenamePhone),
        (keyboard(KeyLayer::Letters), Target::Key('w')),
        (keyboard(KeyLayer::Letters), Target::Key('o')),
        (keyboard(KeyLayer::Letters), Target::KeyLayer(KeyLayer::Numbers)),
        (keyboard(KeyLayer::Numbers), Target::Key('2')),
        (keyboard(KeyLayer::Numbers), Target::Backspace),
        (keyboard(KeyLayer::Numbers), Target::SaveName),
        (detail, Target::Back),
    ];
    let before = shown.load(Ordering::Relaxed);
    for (screen, target) in steps {
        sim.tap(button(screen, target)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(shown.load(Ordering::Relaxed) > before, "the car saw nothing of it");
    assert_eq!(received.lock().unwrap().len(), 0, "touches went through to the iPhone");

    // Only the main screen has this button, so every step has led to where it should
    sim.tap(CAR_PLAY_BUTTON).await;
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn car_menu_is_requested_from_the_car() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let (_answers, received) = sim.record_touches();
    let (_video, _) = sim.stream_video().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    sim.tap_icon().await;
    sim.tap(CAR_MENU_BUTTON).await;
    let requests = sim
        .car
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.get_type() == CommandType::RequestUI)
        .count();
    assert_eq!(requests, 1);
    assert_eq!(received.lock().unwrap().len(), 0);

    // The app is gone, in case the car comes back to CarPlay
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn button_of_the_car_leads_from_the_app_to_carplay() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let (_answers, received) = sim.record_touches();
    let (_video, _) = sim.stream_video().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    sim.tap_icon().await;
    let request = Command::RequestUI(CommandRequestUI { url: None });
    let response = sim.car.handle().send_command(request).unwrap();
    assert_eq!(response.await.unwrap().status, HttpStatus::Ok);
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn iphone_gets_our_icon_instead_of_the_cars() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let info = sim.phone.info_cached();
    let png = include_bytes!("../../assets/catplay-ios-icon-120.png");
    // Legacy oemIcon is omitted so iOS doesn't treat it as a monochrome mask.
    assert!(info.oem_icon.is_none());
    assert_eq!(info.oem_icons[0].image_data.as_ref(), png);
    assert!(info.oem_icons.iter().all(|icon| icon.prerendered.to_bool()));
    assert_eq!(info.oem_icon_label.as_deref(), Some("CatPlay"));
    assert!(info.oem_icon_visible.to_bool());
    let sizes: Vec<_> = info
        .oem_icons
        .iter()
        .map(|icon| (icon.width_pixels, icon.height_pixels))
        .collect();
    assert_eq!(sizes, [(120, 120), (180, 180), (256, 256)]);
}

/// Simulated iPhones say that this is their address.
const SIM_PHONE: MacAddr6 = MacAddr6::new(0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA);

#[tokio::test]
async fn session_tells_who_is_connected_until_it_ends() {
    let phones = PhoneControl::default();
    let (ops, _rx) = mpsc::unbounded();
    let (iphone, addr) = listen(CarPlayRxSession::new(TxAdapter::new(ops)).with_phone_control(phones.clone()));
    assert_eq!(phones.status().connected, None);
    let server = spawn(run_until_closed(iphone));
    let _phone = tokio::time::timeout(Duration::from_secs(1), connect_raw(addr)).await;
    let peer = phones.status().connected.expect("nobody is connected");
    assert_eq!(peer.bt_mac, Some(SIM_PHONE));
    assert_eq!(peer.name, "iPhone");
    drop(server);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(phones.status().connected, None);
}

#[tokio::test]
async fn dismissed_iphone_is_turned_away() {
    let phones = PhoneControl::default();
    phones.disconnect(Some(SIM_PHONE));
    let (ops, _rx) = mpsc::unbounded();
    let (iphone, addr) = listen(CarPlayRxSession::new(TxAdapter::new(ops)).with_phone_control(phones.clone()));
    let _server = spawn(run_until_closed(iphone));
    let phone = tokio::time::timeout(Duration::from_secs(5), connect_raw(addr))
        .await
        .expect("no answer");
    assert!(phone.is_err());
    assert_eq!(phones.status().connected, None);
}

async fn run_until_closed(mut iphone: RtspHelper) {
    while iphone.reconcile().await.is_ok() {
        iphone.sleep().await;
    }
}

/// Connects another iPhone to the same dongle, and expects it to be turned away.
async fn try_to_connect(sim: &Sim, phones: PhoneControl, shared: AirPlayServerShared) {
    let session = CarPlayRxSession::new(TxAdapter::new(sim.ops.clone())).with_phone_control(phones);
    let (iphone, addr) = listen_shared(session, shared);
    let _server = spawn(run_until_closed(iphone));
    let phone = tokio::time::timeout(Duration::from_secs(5), connect_raw(addr))
        .await
        .expect("no answer");
    assert!(phone.is_err(), "it was let in");
    drop(phone);
    tokio::time::sleep(Duration::from_millis(700)).await;
}

#[tokio::test]
async fn iphone_that_is_turned_away_does_not_end_the_session_of_another() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let (_answers, received) = sim.record_touches();
    let (_video, pushed) = sim.stream_video().await;
    let touches = || std::mem::take(&mut *received.lock().unwrap()).len();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The user has dismissed it
    let phones = PhoneControl::default();
    phones.disconnect(Some(SIM_PHONE));
    try_to_connect(&sim, phones, AirPlayServerShared::new()).await;
    sim.tap((600, 300)).await;
    assert_eq!(touches(), 2);

    // It is welcome, but the other one was faster
    try_to_connect(&sim, PhoneControl::default(), sim.shared.clone()).await;
    sim.tap((600, 300)).await;
    assert_eq!(touches(), 2);
    let before = pushed.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(pushed.load(Ordering::Relaxed) > before, "the video has stopped");
}

#[tokio::test]
async fn late_goodbye_of_an_iphone_does_not_end_the_session_of_the_next() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let (_answers, received) = sim.record_touches();
    let _video = sim.stream_video().await;
    let handle = detached_handle();
    sim.ops
        .unbounded_send(TxAdapterOp::IphoneDisconnected { handle })
        .unwrap();
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn finger_that_is_down_while_the_app_opens_is_lifted_on_the_iphone() {
    let sim = Sim::start(SimCar::default(), |_| {}).await;
    let _video = sim.stream_video().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    sim.touch_at(true, 600, 300);
    let down = sim.next_command().await;
    sim.tap_icon().await;
    let expected = |down| {
        Some(
            TouchScreenSingleReport::new(down, 600, 300)
                .to_bytes()
                .to_vec(),
        )
    };
    let report = |mut command: CommandPending| {
        command.respond_ok();
        match command.command() {
            Command::HidSendReport(report) => Some(report.hid_report.as_ref().to_vec()),
            _ => None,
        }
    };
    assert_eq!(report(down), expected(true));
    assert_eq!(report(sim.next_command().await), expected(false));

    // The rest of the touch is for nobody
    let (_answers, received) = sim.record_touches();
    sim.touch_at(true, 610, 300);
    sim.touch_at(false, 610, 300);
    sim.tap(CAR_PLAY_BUTTON).await;
    assert_eq!(received.lock().unwrap().len(), 0);
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2, "the app was not left");
}

#[tokio::test]
async fn car_may_ignore_the_request_for_its_menu() {
    let car = SimCar {
        ignores_menu_requests: true,
        ..Default::default()
    };
    let mut sim = Sim::start(car, |_| {}).await;
    let (_answers, received) = sim.record_touches();
    let _video = sim.stream_video().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    sim.tap_icon().await;
    sim.tap(CAR_MENU_BUTTON).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        sim.car_session_ended
            .try_recv()
            .is_err_and(|err| err == oneshot::error::TryRecvError::Empty),
        "the car's session is over"
    );
    sim.tap((600, 300)).await;
    assert_eq!(received.lock().unwrap().len(), 2);
}
