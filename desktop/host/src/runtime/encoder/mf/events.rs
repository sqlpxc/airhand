//! One outstanding MF event request, one bounded delivery slot. Only the
//! encoding thread submits requests and changes the transform's input state.
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{AgileReference, Ref, Result as WinResult, implement};

type Target = AgileReference<IMFMediaEventGenerator>;

fn kind(event: &IMFMediaEvent) -> WinResult<i32> {
    unsafe {
        event.GetStatus()?.ok()?;
        Ok(event.GetType()? as i32)
    }
}

#[implement(IMFAsyncCallback)]
struct OnEvent {
    // The generator holds the callback. A strong back reference would keep
    // a stalled encoder alive indefinitely, even after timeout and shutdown.
    target: Weak<Target>,
    tx: mpsc::SyncSender<WinResult<i32>>,
}

impl IMFAsyncCallback_Impl for OnEvent_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> WinResult<()> {
        if let Some(target) = self.target.upgrade() {
            let event = (|| unsafe {
                let event = target.resolve()?.EndGetEvent(result.ok()?)?;
                kind(&event)
            })();
            let _ = self.tx.try_send(event);
        }
        Ok(())
    }
}

struct Waiter {
    _target: Arc<Target>,
    callback: IMFAsyncCallback,
    rx: mpsc::Receiver<WinResult<i32>>,
    pending: bool,
}

impl Waiter {
    fn new(generator: &IMFMediaEventGenerator) -> WinResult<Self> {
        let target = Arc::new(AgileReference::new(generator)?);
        let (tx, rx) = mpsc::sync_channel(1);
        let callback: IMFAsyncCallback = OnEvent {
            target: Arc::downgrade(&target),
            tx,
        }
        .into();
        unsafe { generator.BeginGetEvent(&callback, None)? };
        Ok(Self {
            _target: target,
            callback,
            rx,
            pending: true,
        })
    }
}

pub(super) struct Events {
    generator: IMFMediaEventGenerator,
    waiter: Option<Waiter>,
}

impl Events {
    #[cfg(test)]
    pub(super) fn callback_enabled(&self) -> bool {
        self.waiter.is_some()
    }

    pub(super) fn new(generator: IMFMediaEventGenerator) -> Result<Self> {
        let waiter = match Waiter::new(&generator) {
            Ok(waiter) => Some(waiter),
            Err(e)
                if matches!(
                    e.code(),
                    MF_E_MULTIPLE_BEGIN | MF_E_MULTIPLE_SUBSCRIBERS | MF_E_SHUTDOWN
                ) =>
            {
                return Err(e).context("BeginGetEvent");
            }
            Err(e) => {
                // Only fall back if no subscription was ever accepted.
                tracing::warn!("MFT event callback unavailable, using GetEvent: {e}");
                None
            }
        };
        Ok(Self { generator, waiter })
    }

    pub(super) fn next(&mut self, deadline: Instant) -> Result<i32> {
        let left = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .context("the hardware encoder didn't respond in time")
        };
        if let Some(waiter) = &mut self.waiter {
            // A timeout does not cancel BeginGetEvent. Never rearm until
            // EndGetEvent has delivered the previous event (or its error).
            if !waiter.pending {
                left()?;
                unsafe { self.generator.BeginGetEvent(&waiter.callback, None) }
                    .context("BeginGetEvent")?;
                waiter.pending = true;
            }
            let event = waiter
                .rx
                .recv_timeout(left()?)
                .context("waiting for MFT event")?;
            waiter.pending = false;
            return event.context("MFT event");
        }
        loop {
            let remaining = left()?;
            match unsafe { self.generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => return kind(&event).context("MFT event"),
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(remaining.min(Duration::from_millis(1)));
                }
                Err(e) => return Err(e).context("GetEvent"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, S_OK};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::core::{GUID, HRESULT, IUnknown};

    #[implement(IMFMediaEventGenerator)]
    struct Source(IMFMediaEventQueue);

    impl IMFMediaEventGenerator_Impl for Source_Impl {
        fn GetEvent(
            &self,
            flags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
        ) -> WinResult<IMFMediaEvent> {
            unsafe { self.0.GetEvent(flags.0) }
        }

        fn BeginGetEvent(
            &self,
            callback: Ref<IMFAsyncCallback>,
            state: Ref<IUnknown>,
        ) -> WinResult<()> {
            unsafe { self.0.BeginGetEvent(callback.ok()?, state.as_ref()) }
        }

        fn EndGetEvent(&self, result: Ref<IMFAsyncResult>) -> WinResult<IMFMediaEvent> {
            unsafe { self.0.EndGetEvent(result.ok()?) }
        }

        fn QueueEvent(
            &self,
            kind: u32,
            extended: *const GUID,
            status: HRESULT,
            value: *const PROPVARIANT,
        ) -> WinResult<()> {
            unsafe { self.0.QueueEventParamVar(kind, extended, status, value) }
        }
    }

    #[test]
    fn callback_preserves_order_rearms_and_releases_timed_out_requests() {
        if !super::super::mf_available() {
            return;
        }
        super::super::ensure_init().unwrap();
        let queue = unsafe { MFCreateEventQueue() }.unwrap();
        let mut events = Events::new(Source(queue.clone()).into()).unwrap();
        assert!(events.waiter.is_some());
        let deadline = || Instant::now() + Duration::from_secs(2);
        let send = |kind: MF_EVENT_TYPE, status| unsafe {
            queue
                .QueueEventParamVar(kind.0 as u32, &GUID::zeroed(), status, std::ptr::null())
                .unwrap();
        };
        assert!(
            events
                .next(Instant::now() + Duration::from_millis(5))
                .is_err()
        );
        send(METransformNeedInput, S_OK);
        send(METransformNeedInput, S_OK);
        send(METransformHaveOutput, S_OK);
        send(MEError, E_FAIL);
        assert_eq!(events.next(deadline()).unwrap(), METransformNeedInput.0);
        assert_eq!(events.next(deadline()).unwrap(), METransformNeedInput.0);
        assert_eq!(events.next(deadline()).unwrap(), METransformHaveOutput.0);
        assert!(events.next(deadline()).is_err());
        assert!(
            events
                .next(Instant::now() + Duration::from_millis(5))
                .is_err()
        );
        let target = Arc::downgrade(&events.waiter.as_ref().unwrap()._target);
        drop(events);
        assert!(target.upgrade().is_none());
        unsafe { queue.Shutdown() }.unwrap();
    }
}
