use std::collections::{HashMap, VecDeque};

use catplay_carplay::{
    carplay_rx::AirPlayReceiverHandleRef,
    msg::{Command, CommandHidSendReport, HidDevice},
    rtsp_frame::{HttpStatus, RtspError, RtspFuture},
};
use catplay_util::futures_xordered::FuturesOrdered;
use log::{error, warn};

use super::hid_touch_layout::TouchLayout;

/// Reports sent to the iPhone without a response yet. Further reports wait here, where moves can still be merged,
/// instead of piling up in the socket and replaying late after a Wi-Fi stall.
const MAX_INFLIGHT: usize = 4;

/// Forwards the car's HID reports to the iPhone in order.
///
/// The car already got its response, so nothing here can affect the car's session.
pub(super) struct HidForwarder {
    phone: AirPlayReceiverHandleRef,
    queue: HidQueue,
    inflight: FuturesOrdered<RtspFuture>,
}

impl HidForwarder {
    pub fn new(phone: AirPlayReceiverHandleRef, devices: &[HidDevice]) -> Self {
        Self {
            phone,
            queue: HidQueue::new(devices),
            inflight: Default::default(),
        }
    }

    pub fn push(&mut self, report: CommandHidSendReport) {
        self.queue.push(report);
        self.pump();
    }

    /// Sends everything that is waiting, so that a following command can't overtake it.
    pub fn flush(&mut self) {
        while let Some(report) = self.queue.pop() {
            self.send(report);
        }
    }

    /// Tells the iPhone that all fingers are gone, for when it gets no more touches while some may be down.
    pub fn lift_fingers(&mut self) {
        self.queue.lift_fingers();
        self.pump();
    }

    pub fn inflight_mut(&mut self) -> &mut FuturesOrdered<RtspFuture> {
        &mut self.inflight
    }

    pub fn reconcile(&mut self) {
        match self.inflight.take() {
            Some(Ok(response)) if response.status != HttpStatus::Ok => {
                warn!("iPhone rejected HID report with status {}", response.status);
            }
            Some(Err(err)) => {
                error!("iPhone failed to respond to HID report: {err}");
                self.close("Sanity violation: command timeout");
            }
            _ => {}
        }

        self.pump();
    }

    fn pump(&mut self) {
        while self.inflight.len() < MAX_INFLIGHT {
            let Some(report) = self.queue.pop() else { break };
            self.send(report);
        }
    }

    fn send(&mut self, report: CommandHidSendReport) {
        match self.phone.send_command(Command::HidSendReport(report)) {
            Ok(response) => self.inflight.push_back(response),
            Err(err) => {
                error!("Failed to schedule HID report: {err}");
                self.close("Sanity violation: failed to schedule command");
            }
        }
    }

    /// Drops what is waiting, or every queued report would be sent to the closed session and fail one by one.
    fn close(&mut self, reason: &str) {
        self.queue.pending.clear();
        self.phone.close(RtspError::UnexpectedState(reason.into()));
    }
}

struct HidQueue {
    layouts: HashMap<String, TouchLayout>,
    pending: VecDeque<CommandHidSendReport>,
    /// Last report handed out for each touchscreen.
    last_sent: HashMap<String, CommandHidSendReport>,
}

impl HidQueue {
    fn new(devices: &[HidDevice]) -> Self {
        Self {
            layouts: devices
                .iter()
                .filter_map(|d| Some((d.uuid.clone(), TouchLayout::parse(d.hid_descriptor.as_ref())?)))
                .collect(),
            pending: Default::default(),
            last_sent: Default::default(),
        }
    }

    fn push(&mut self, report: CommandHidSendReport) {
        if self.supersedes_newest(&report) {
            self.pending.pop_back();
        }
        self.pending.push_back(report);
    }

    fn lift_fingers(&mut self) {
        let newest = |uuid: &String| {
            let waiting = self
                .pending
                .iter()
                .rev()
                .find(|report| report.uuid == *uuid);
            waiting.or_else(|| self.last_sent.get(uuid))
        };
        let lifted: Vec<_> = self
            .layouts
            .iter()
            .filter_map(|(uuid, layout)| {
                Some(CommandHidSendReport {
                    uuid: uuid.clone(),
                    hid_report: layout.lifted(newest(uuid)?.hid_report.as_ref())?.into(),
                    // That of the last touch would be from the past
                    timestamp: None,
                })
            })
            .collect();
        for report in lifted {
            self.push(report);
        }
    }

    /// True if the newest waiting report is a move that `report` makes redundant.
    ///
    /// The report before it must have the same state too. Otherwise the newest one is what puts a finger down,
    /// and dropping it would shift where the touch started.
    fn supersedes_newest(&self, report: &CommandHidSendReport) -> bool {
        let Some(layout) = self.layouts.get(&report.uuid) else {
            return false;
        };
        let Some(newest) = self.pending.back().filter(|n| n.uuid == report.uuid) else {
            return false;
        };
        let Some(before) = self
            .pending
            .iter()
            .rev()
            .skip(1)
            .find(|r| r.uuid == report.uuid)
            .or_else(|| self.last_sent.get(&report.uuid))
        else {
            return false;
        };

        let newest = newest.hid_report.as_ref();
        layout.same_state(newest, report.hid_report.as_ref()) && layout.same_state(before.hid_report.as_ref(), newest)
    }

    fn pop(&mut self) -> Option<CommandHidSendReport> {
        let report = self.pending.pop_front()?;
        if self.layouts.contains_key(&report.uuid) {
            self.last_sent.insert(report.uuid.clone(), report.clone());
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use async_trait::async_trait;
    use catplay_carplay::{
        carplay_rx::AirPlayReceiverHandle,
        clock::MediaClockBox,
        modes::{AirPlayModeState, AppState, ChangeModes, Resource},
        rtsp_frame::{RtspDrain, RtspMethod, RtspQueue, RtspRequest, RtspResponse, RtspResult},
    };
    use catplay_csm::decoder::CsmPacketBox;
    use catplay_hid::TouchScreenSingleReport;
    use catplay_util::EventSleeper;

    const TOUCH: &str = "touch";
    const BUTTONS: &str = "buttons";

    fn queue() -> HidQueue {
        HidQueue::new(&[
            HidDevice {
                uuid: TOUCH.into(),
                hid_descriptor: TouchScreenSingleReport::descriptor(1280, 720).into(),
                ..Default::default()
            },
            HidDevice {
                uuid: BUTTONS.into(),
                ..Default::default()
            },
        ])
    }

    fn touch(down: bool, x: u16) -> CommandHidSendReport {
        CommandHidSendReport {
            uuid: TOUCH.into(),
            hid_report: TouchScreenSingleReport::new(down, x, 0).to_bytes().into(),
            timestamp: Some(x.into()),
        }
    }

    fn button(value: u8) -> CommandHidSendReport {
        CommandHidSendReport {
            uuid: BUTTONS.into(),
            hid_report: [value].into(),
            timestamp: None,
        }
    }

    fn drain(queue: &mut HidQueue) -> Vec<CommandHidSendReport> {
        std::iter::from_fn(|| queue.pop()).collect()
    }

    #[test]
    fn stalled_swipe_keeps_down_latest_move_and_up() {
        let mut queue = queue();
        queue.push(touch(true, 1));
        for x in 2..=500 {
            queue.push(touch(true, x));
        }
        queue.push(touch(false, 500));

        assert_eq!(drain(&mut queue), vec![touch(true, 1), touch(true, 500), touch(false, 500)]);
    }

    #[test]
    fn every_tap_survives() {
        let mut queue = queue();
        let taps: Vec<_> = (0..50)
            .flat_map(|x| [touch(true, x), touch(false, x)])
            .collect();
        for report in &taps {
            queue.push(report.clone());
        }

        assert_eq!(drain(&mut queue), taps);
    }

    #[test]
    fn moves_merge_after_the_finger_down_was_sent() {
        let mut queue = queue();
        queue.push(touch(true, 1));
        assert_eq!(queue.pop(), Some(touch(true, 1)));

        queue.push(touch(true, 2));
        queue.push(touch(true, 3));
        assert_eq!(drain(&mut queue), vec![touch(true, 3)]);
    }

    #[test]
    fn first_report_of_a_session_is_kept() {
        let mut queue = queue();
        queue.push(touch(true, 1));
        queue.push(touch(true, 2));

        assert_eq!(drain(&mut queue), vec![touch(true, 1), touch(true, 2)]);
    }

    #[test]
    fn other_devices_keep_every_report_and_their_order() {
        let mut queue = queue();
        let reports = vec![
            touch(true, 1),
            button(1),
            button(1),
            button(1),
            touch(true, 2),
            button(0),
            touch(true, 3),
        ];
        for report in &reports {
            queue.push(report.clone());
        }

        assert_eq!(drain(&mut queue), reports);
    }

    #[test]
    fn fingers_are_lifted_where_they_were() {
        let mut queue = queue();
        queue.lift_fingers();
        assert_eq!(drain(&mut queue), [], "never touched");

        let up = CommandHidSendReport {
            timestamp: None,
            ..touch(false, 7)
        };
        // Whether the iPhone has got the touch already or not
        queue.push(touch(true, 7));
        queue.lift_fingers();
        assert_eq!(drain(&mut queue), [touch(true, 7), up.clone()]);
        queue.push(touch(true, 7));
        drain(&mut queue);
        queue.lift_fingers();
        assert_eq!(drain(&mut queue), [up]);
        queue.lift_fingers();
        assert_eq!(drain(&mut queue), [], "lifted already");
    }

    /// Records what is sent and answers only when the test does.
    struct FakePhone {
        rtsp: RtspQueue,
        sent: Mutex<Vec<CommandHidSendReport>>,
        closed: Mutex<bool>,
    }

    #[async_trait]
    impl AirPlayReceiverHandle for FakePhone {
        fn send_command(&self, cmd: Command) -> RtspResult<RtspFuture> {
            let Command::HidSendReport(report) = cmd else {
                panic!("unexpected {cmd:?}")
            };
            self.sent.lock().unwrap().push(report);
            Ok(self
                .rtsp
                .request_timeout(RtspRequest::new(RtspMethod::Post, "/command"), Duration::from_secs(10)))
        }

        fn close(&self, _err: RtspError) {
            *self.closed.lock().unwrap() = true;
        }

        fn media_clock(&self) -> MediaClockBox {
            unimplemented!()
        }
        fn send_command_and_forget(&self, _cmd: Command) {
            unimplemented!()
        }
        fn send_hid_report(&self, _ts: Instant, _device: &HidDevice, _report: &[u8]) {
            unimplemented!()
        }
        fn send_iap2(&self, _csm: CsmPacketBox) {
            unimplemented!()
        }
        fn request_keyframe(&self) {
            unimplemented!()
        }
        fn request_display_keyframe(&self, _uuid: &str) {
            unimplemented!()
        }
        fn request_ui(&self, _url: &str) {
            unimplemented!()
        }
        fn iface(&self) -> &str {
            unimplemented!()
        }
        fn is_wireless(&self) -> bool {
            unimplemented!()
        }
        async fn change_modes(&self, _modes: ChangeModes) -> RtspResult<AirPlayModeState> {
            unimplemented!()
        }
        async fn change_resource_mode(&self, _resource: Resource) -> RtspResult<AirPlayModeState> {
            unimplemented!()
        }
        async fn change_app_state(&self, _app_state: AppState) -> RtspResult<AirPlayModeState> {
            unimplemented!()
        }
        fn is_car(&self) -> bool {
            unimplemented!()
        }
        fn is_mirroring(&self) -> bool {
            unimplemented!()
        }
    }

    fn forwarder() -> (HidForwarder, Arc<FakePhone>, RtspDrain) {
        let (rtsp, drain) = RtspQueue::fifo();
        let phone = Arc::new(FakePhone {
            rtsp,
            sent: Default::default(),
            closed: Default::default(),
        });
        let forwarder = HidForwarder {
            phone: phone.clone(),
            queue: queue(),
            inflight: Default::default(),
        };
        (forwarder, phone, drain)
    }

    #[tokio::test]
    async fn stalled_phone_gets_the_latest_position_once_it_recovers() {
        let (mut forwarder, phone, drain) = forwarder();
        for x in 1..=100 {
            forwarder.push(touch(true, x));
        }
        forwarder.push(touch(false, 100));

        let mut expected: Vec<_> = (1..=4).map(|x| touch(true, x)).collect();
        assert_eq!(*phone.sent.lock().unwrap(), expected);

        for _ in 0..2 {
            drain.feed(RtspResponse::new(None, HttpStatus::Ok));
            forwarder.inflight_mut().sleep().await;
            forwarder.reconcile();
        }

        expected.extend([touch(true, 100), touch(false, 100)]);
        assert_eq!(*phone.sent.lock().unwrap(), expected);
        assert!(!*phone.closed.lock().unwrap());
    }

    #[tokio::test]
    async fn flush_sends_everything_in_order() {
        let (mut forwarder, phone, _drain) = forwarder();
        let taps: Vec<_> = (0..5)
            .flat_map(|x| [touch(true, x), touch(false, x)])
            .collect();
        for report in &taps {
            forwarder.push(report.clone());
        }
        assert_eq!(phone.sent.lock().unwrap().len(), MAX_INFLIGHT);

        forwarder.flush();
        assert_eq!(*phone.sent.lock().unwrap(), taps);
    }

    #[tokio::test]
    async fn lost_response_closes_the_phone_session() {
        let (mut forwarder, phone, mut drain) = forwarder();
        for x in 0..10 {
            forwarder.push(button(x));
        }

        drain.close();
        forwarder.inflight_mut().sleep().await;
        forwarder.reconcile();

        assert!(*phone.closed.lock().unwrap());
        assert_eq!(phone.sent.lock().unwrap().len(), MAX_INFLIGHT);
    }
}
