//! Exercise the AppKit teardown sequence from #438 on the main thread.
//! Observing nextResponder reproduces the dynamic subclass without a Touch Bar.
use accesskit::{ActionHandler, ActionRequest, ActivationHandler, TreeUpdate};
use accesskit_macos::SubclassingAdapter;
use objc2::{
    msg_send,
    rc::{Id, autoreleasepool},
    runtime::{AnyClass, AnyObject},
};
use objc2_app_kit::NSView;
use objc2_foundation::{MainThreadMarker, NSObject, NSString};
use std::{cell::Cell, ffi::c_void, ptr, rc::Rc};

struct Activation(Rc<Cell<bool>>);
impl ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.0.set(true);
        None
    }
}

struct NoopAction;
impl ActionHandler for NoopAction {
    fn do_action(&mut self, _request: ActionRequest) {}
}

fn adapter(view: &NSView) -> (SubclassingAdapter, Rc<Cell<bool>>) {
    let requested = Rc::new(Cell::new(false));
    let view_ptr = ptr::from_ref(view).cast_mut().cast();
    let adapter =
        unsafe { SubclassingAdapter::new(view_ptr, Activation(requested.clone()), NoopAction) };
    (adapter, requested)
}

// KVO hides its dynamic subclass from the Objective-C class selector.
fn runtime_class(view: &NSView) -> &'static AnyClass {
    let object: &AnyObject = view;
    object.class()
}

fn query(view: &NSView) {
    let _: *mut AnyObject = unsafe { msg_send![view, accessibilityChildren] };
    let _: *mut AnyObject = unsafe { msg_send![view, accessibilityFocusedUIElement] };
}

struct Observation<'a> {
    view: &'a NSView,
    observer: Id<NSObject>,
    key: Id<NSString>,
}

impl<'a> Observation<'a> {
    fn new(view: &'a NSView) -> Self {
        let observer = NSObject::new();
        let key = NSString::from_str("nextResponder");
        let before = runtime_class(view);
        let _: () = unsafe {
            msg_send![view, addObserver: &*observer, forKeyPath: &*key,
                options: 0usize, context: ptr::null_mut::<c_void>()]
        };
        let observation = Self {
            view,
            observer,
            key,
        };
        assert!(
            !ptr::eq(before, runtime_class(view)),
            "KVO did not subclass the view"
        );
        observation
    }
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        let _: () = unsafe {
            msg_send![self.view, removeObserver: &*self.observer, forKeyPath: &*self.key,
                context: ptr::null_mut::<c_void>()]
        };
    }
}

fn adapter_drops_first(view: &NSView) {
    let original = runtime_class(view);
    let (first, requested) = adapter(view);
    let accesskit = runtime_class(view);
    assert!(!ptr::eq(original, accesskit));
    let observation = Observation::new(view);
    let observed = runtime_class(view);

    drop(first);
    assert!(ptr::eq(runtime_class(view), observed));
    assert_eq!(Rc::strong_count(&requested), 1, "handler still retained");
    query(view);
    assert!(!requested.get());

    // Installing again must reuse the existing AccessKit layer below KVO.
    let (second, requested) = adapter(view);
    assert!(ptr::eq(runtime_class(view), observed));
    query(view);
    assert!(requested.get());
    drop(second);
    drop(observation);
    assert!(ptr::eq(runtime_class(view), accesskit));
    query(view);
    drop(adapter(view));
    assert!(ptr::eq(runtime_class(view), original));
}

fn observer_drops_first(view: &NSView) {
    let original = runtime_class(view);
    let (adapter, requested) = adapter(view);
    drop(Observation::new(view));
    query(view);
    assert!(requested.get());
    drop(adapter);
    assert!(ptr::eq(runtime_class(view), original));
}

fn already_observed(view: &NSView) {
    let original = runtime_class(view);
    let observation = Observation::new(view);
    let observed = runtime_class(view);
    let (mut first, requested) = adapter(view);
    let _ = first.update_view_focus_state(true);
    query(view);
    assert!(!requested.get());
    drop(first);
    assert!(ptr::eq(runtime_class(view), observed));

    let (mut second, requested) = adapter(view);
    drop(observation);
    assert!(ptr::eq(runtime_class(view), original));
    let _ = second.update_view_focus_state(true);
    query(view);
    assert!(
        requested.get(),
        "AccessKit did not activate after KVO removal"
    );
    drop(second);
    assert!(ptr::eq(runtime_class(view), original));
}

fn main() {
    let mtm = MainThreadMarker::new().expect("kvo_drop must run on the main thread");
    autoreleasepool(|_| {
        for check in [adapter_drops_first, observer_drops_first, already_observed] {
            let view = unsafe { NSView::new(mtm) };
            check(&view);
        }
    });
    println!("kvo_drop: ok");
}
