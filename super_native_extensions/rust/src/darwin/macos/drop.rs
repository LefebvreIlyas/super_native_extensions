use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ptr::NonNull,
    rc::{Rc, Weak},
};

use block2::RcBlock;
use irondash_engine_context::EngineContext;
use irondash_message_channel::{Late, Value};
use irondash_run_loop::{platform::PollSession, RunLoop};
use objc2::{
    ffi::NSInteger,
    msg_send, msg_send_id,
    rc::{Id, WeakId},
    runtime::{AnyClass, AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel},
    sel, ClassType,
};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingInfo, NSDraggingItem,
    NSDraggingItemEnumerationOptions, NSFilePromiseReceiver, NSPasteboardItem, NSView,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSDictionary, NSMutableArray, NSRect, NSString,
};

use crate::{
    api_model::DropOperation,
    drop_manager::{
        BaseDropEvent, DropEvent, DropItem, DropSessionId, ItemPreviewRequest,
        PlatformDropContextDelegate, PlatformDropContextId, IMPLICIT_VIEW_ID,
    },
    error::{NativeExtensionsError, NativeExtensionsResult},
    log::OkLog,
    platform_impl::platform::os::util::{flip_rect, ns_image_from_image_data},
    reader_manager::RegisteredDataReader,
    value_promise::PromiseResult,
};

use super::{drag_common::DropOperationExt, util::class_builder_from_name, PlatformDataReader};

pub struct PlatformDropContext {
    id: PlatformDropContextId,
    weak_self: Late<Weak<Self>>,
    engine_handle: i64,
    // Views registered for dragging. They go away with their windows.
    views: RefCell<HashMap<i64 /* Flutter view id */, WeakId<NSView>>>,
    delegate: Weak<dyn PlatformDropContextDelegate>,
    sessions: RefCell<HashMap<isize /* draggingSequenceNumber */, Rc<Session>>>,
}

static ONCE: std::sync::Once = std::sync::Once::new();

/// View that the drag is over. Single drag can visit multiple windows.
#[derive(Clone)]
struct DropTarget {
    view_id: i64,
    view: Id<NSView>,
}

struct Session {
    context_id: PlatformDropContextId,
    context_delegate: Weak<dyn PlatformDropContextDelegate>,
    id: DropSessionId,
    // Last view that the drag entered.
    view_id: Cell<i64>,
    last_operation: Cell<DropOperation>,
    reader: Rc<PlatformDataReader>,
    registered_reader: RegisteredDataReader,
}

thread_local! {
    static CONTEXTS: RefCell<Vec<Weak<PlatformDropContext>>> = const { RefCell::new(Vec::new()) };
}

impl Session {
    fn context_delegate(&self) -> NativeExtensionsResult<Rc<dyn PlatformDropContextDelegate>> {
        self.context_delegate
            .upgrade()
            .ok_or_else(|| NativeExtensionsError::OtherError("missing context delegate".into()))
    }

    fn event_from_dragging_info(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
        accepted_operation: Option<DropOperation>,
    ) -> NativeExtensionsResult<DropEvent> {
        let delegate = self.context_delegate()?;

        let dragging_sequence_number = unsafe { dragging_info.draggingSequenceNumber() };
        let drag_contexts = delegate.get_platform_drag_contexts();
        let local_data = drag_contexts
            .iter()
            .map(|c| c.get_local_data(dragging_sequence_number))
            .find(|c| c.is_some())
            .flatten()
            .unwrap_or_default();

        let location = unsafe { dragging_info.draggingLocation() }; // window coordinates
        let location = target.view.convertPoint_fromView(location, None);

        let operation_mask = unsafe { dragging_info.draggingSourceOperationMask() };

        let mut items = Vec::new();
        for (index, item) in self.reader.get_items_sync()?.iter().enumerate() {
            items.push(DropItem {
                item_id: (*item).into(),
                formats: self.reader.get_formats_for_item_sync(*item)?,
                local_data: local_data.get(index).cloned().unwrap_or(Value::Null),
            })
        }

        Ok(DropEvent {
            session_id: self.id,
            view_id: target.view_id,
            location_in_view: location.into(),
            allowed_operations: DropOperation::from_platform_mask(operation_mask),
            accepted_operation,
            items,
            reader: Some(self.registered_reader.clone()),
        })
    }

    fn dragging_updated(
        self: &Rc<Self>,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<NSDragOperation> {
        let delegate = self.context_delegate()?;

        let view_id = target.view_id;
        if self.view_id.replace(view_id) != view_id {
            // The answer of the previous view says nothing about this one.
            self.last_operation.set(DropOperation::None);
        }

        let event = self.event_from_dragging_info(target, dragging_info, None)?;
        let session_clone = self.clone();
        delegate.send_drop_update(
            self.context_id,
            event,
            Box::new(move |res| {
                let res = res.ok_log().unwrap_or(DropOperation::None);
                if session_clone.view_id.get() == view_id {
                    session_clone.last_operation.set(res);
                }
            }),
        );

        Ok(self.last_operation.get().to_platform())
    }

    fn dragging_exited(
        &self,
        target: &DropTarget,
        _dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<()> {
        if self.view_id.get() != target.view_id {
            // The drag has already entered another window.
            return Ok(());
        }
        self.context_delegate()?.send_drop_leave(
            self.context_id,
            BaseDropEvent {
                session_id: self.id,
            },
        );
        Ok(())
    }

    fn enumerate_items<F>(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
        f: F,
    ) where
        F: Fn(NonNull<NSDraggingItem>, NSInteger, NonNull<Bool>) + 'static,
    {
        let block = RcBlock::new(f);
        unsafe {
            let class =
                Id::retain(NSPasteboardItem::class() as *const _ as *mut AnyObject).unwrap();

            dragging_info
                .enumerateDraggingItemsWithOptions_forView_classes_searchOptions_usingBlock(
                    NSDraggingItemEnumerationOptions(0),
                    Some(&target.view),
                    &NSArray::from_vec(vec![class]),
                    &NSDictionary::dictionary(),
                    &block,
                );
        }
    }

    fn prepare_for_drag_operation(
        self: &Rc<Self>,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<bool> {
        let delegate = self.context_delegate()?;
        let event = self.event_from_dragging_info(target, dragging_info, None)?;
        let animates = Rc::new(Cell::new(Bool::NO));

        let self_cloned = self.clone();
        let target_cloned = target.clone();
        let animates_cloned = animates.clone();
        self.enumerate_items(target, dragging_info, move |dragging_item, index, _| {
            let dragging_item = unsafe { Id::retain(dragging_item.as_ptr()) }.unwrap();
            let item = &event.items.get(index as usize);
            if let Some(item) = item {
                let dragging_frame = unsafe { dragging_item.draggingFrame() };
                let preview_promise = delegate.get_preview_for_item(
                    self_cloned.context_id,
                    ItemPreviewRequest {
                        session_id: self_cloned.id,
                        item_id: item.item_id,
                        size: dragging_frame.size.into(),
                        fade_out_delay: 0.330,  // 20 frames at 60fps
                        fade_out_duration: 0.0, // no animation
                    },
                );
                let mut poll_session = PollSession::new();
                let preview = loop {
                    if let Some(result) = preview_promise.try_take() {
                        match result {
                            PromiseResult::Ok { value } => break value.preview,
                            PromiseResult::Cancelled => break None,
                        }
                    }
                    RunLoop::current()
                        .platform_run_loop
                        .poll_once(&mut poll_session);
                };
                if let Some(preview) = preview {
                    animates_cloned.set(Bool::YES);
                    let mut rect: NSRect = preview.destination_rect.into();
                    flip_rect(&target_cloned.view, &mut rect);
                    match preview.destination_image {
                        Some(image) => {
                            let snapshot = ns_image_from_image_data(vec![image]);
                            unsafe {
                                dragging_item.setDraggingFrame_contents(rect, Some(&snapshot))
                            };
                        }
                        None => unsafe {
                            dragging_item.setDraggingFrame(rect);
                        },
                    }
                }
            }
        });
        unsafe {
            dragging_info.setAnimatesToDestination(animates.get().into());
        }
        Ok(true)
    }

    fn perform_drag_operation(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<bool> {
        let delegate = self.context_delegate()?;
        let event =
            self.event_from_dragging_info(target, dragging_info, Some(self.last_operation.get()))?;
        let done = Rc::new(Cell::new(false));
        let done_clone = done.clone();
        delegate.send_perform_drop(
            self.context_id,
            event,
            Box::new(move |r| {
                r.ok_log();
                done_clone.set(true);
            }),
        );
        let mut poll_session = PollSession::new();
        while !done.get() {
            RunLoop::current()
                .platform_run_loop
                .poll_once(&mut poll_session);
        }
        Ok(true)
    }

    fn dragging_ended(
        &self,
        _dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<()> {
        self.context_delegate()?.send_drop_ended(
            self.context_id,
            BaseDropEvent {
                session_id: self.id,
            },
        );
        Ok(())
    }
}

impl PlatformDropContext {
    pub fn new(
        id: PlatformDropContextId,
        engine_handle: i64,
        delegate: Weak<dyn PlatformDropContextDelegate>,
    ) -> NativeExtensionsResult<Self> {
        ONCE.call_once(prepare_flutter);
        Ok(Self {
            id,
            weak_self: Late::new(),
            engine_handle,
            views: RefCell::new(HashMap::new()),
            delegate,
            sessions: RefCell::new(HashMap::new()),
        })
    }

    pub fn assign_weak_self(&self, weak_self: Weak<Self>) {
        CONTEXTS.with(|c| c.borrow_mut().push(weak_self.clone()));
        self.weak_self.set(weak_self);
    }

    fn registered_view(&self, view_id: i64) -> Option<Id<NSView>> {
        self.views.borrow().get(&view_id).and_then(|v| v.load())
    }

    fn drop_target(&self, view: &NSView) -> Option<DropTarget> {
        self.views
            .borrow()
            .iter()
            .find_map(|(view_id, registered)| {
                let registered = registered.load()?;
                std::ptr::eq(&*registered, view).then(|| DropTarget {
                    view_id: *view_id,
                    view: registered,
                })
            })
    }

    pub fn register_drop_formats(
        &self,
        view_id: i64,
        types: &[String],
    ) -> NativeExtensionsResult<()> {
        let view = match self.registered_view(view_id) {
            Some(view) => view,
            None => match find_flutter_view(self.engine_handle, view_id) {
                Ok(view) => view,
                Err(_) if types.is_empty() => {
                    // The window was closed together with its last region.
                    self.views.borrow_mut().remove(&view_id);
                    return Ok(());
                }
                Err(err) => return Err(err),
            },
        };
        self.views
            .borrow_mut()
            .insert(view_id, WeakId::from_id(&view));

        let types: Vec<_> = types.iter().map(|ty| NSString::from_str(ty)).collect();
        let our_types = NSArray::from_vec(types);
        let promise_receiver_types = unsafe { NSFilePromiseReceiver::readableDraggedTypes() };
        let mut all_types = unsafe { NSMutableArray::<NSString>::array() };

        unsafe {
            all_types.addObjectsFromArray(&our_types);
            all_types.addObjectsFromArray(&promise_receiver_types);
            all_types.addObject(ns_string!("dev.nativeshell.placeholder-item"));
            view.registerForDraggedTypes(&all_types);
        }

        Ok(())
    }

    fn session_for_dragging_info(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<Rc<Session>> {
        let dragging_sequence_number = unsafe { dragging_info.draggingSequenceNumber() };

        let delegate = self
            .delegate
            .upgrade()
            .ok_or_else(|| NativeExtensionsError::OtherError("missing context delegate".into()))?;

        Ok(self
            .sessions
            .borrow_mut()
            .entry(dragging_sequence_number)
            .or_insert_with(|| {
                let pasteboard = unsafe { dragging_info.draggingPasteboard() };
                let platform_reader = PlatformDataReader::from_pasteboard(pasteboard);
                let registered_reader =
                    delegate.register_platform_reader(self.id, platform_reader.clone());
                Rc::new(Session {
                    context_id: self.id,
                    context_delegate: self.delegate.clone(),
                    id: dragging_sequence_number.into(),
                    view_id: Cell::new(target.view_id),
                    last_operation: Cell::new(DropOperation::None),
                    reader: platform_reader,
                    registered_reader,
                })
            })
            .clone())
    }

    fn dragging_updated(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<NSDragOperation> {
        self.session_for_dragging_info(target, dragging_info)?
            .dragging_updated(target, dragging_info)
    }

    fn dragging_exited(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<()> {
        self.session_for_dragging_info(target, dragging_info)?
            .dragging_exited(target, dragging_info)
    }

    fn prepare_for_drag_operation(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<bool> {
        self.session_for_dragging_info(target, dragging_info)?
            .prepare_for_drag_operation(target, dragging_info)
    }

    fn perform_drag_operation(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<bool> {
        self.session_for_dragging_info(target, dragging_info)?
            .perform_drag_operation(target, dragging_info)
    }

    fn dragging_ended(
        &self,
        target: &DropTarget,
        dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
    ) -> NativeExtensionsResult<()> {
        let dragging_sequence_number = unsafe { dragging_info.draggingSequenceNumber() };

        // Every window that the drag visited is notified. The session ends with
        // the last one, unless its window was closed in the meantime.
        let last_view_id = self
            .sessions
            .borrow()
            .get(&dragging_sequence_number)
            .map(|s| s.view_id.get());
        if last_view_id.is_some_and(|id| id != target.view_id && self.registered_view(id).is_some())
        {
            return Ok(());
        }

        let session = self.sessions.borrow_mut().remove(&dragging_sequence_number);
        match session {
            Some(session) => session.dragging_ended(dragging_info),
            None => Ok(()),
        }
    }
}

impl Drop for PlatformDropContext {
    fn drop(&mut self) {
        CONTEXTS
            .try_with(|c| c.borrow_mut().retain(|c| c.strong_count() > 0))
            .ok();
    }
}

/// Finds the view in windows of the application. Engine context only provides
/// the implicit view.
fn find_flutter_view(engine_handle: i64, view_id: i64) -> NativeExtensionsResult<Id<NSView>> {
    let engine_context = EngineContext::get()?;
    if view_id == IMPLICIT_VIEW_ID {
        let view = engine_context.get_flutter_view(engine_handle)?;
        return Ok(unsafe { Id::cast(view) });
    }
    let messenger = engine_context.get_binary_messenger(engine_handle)?;
    let main_thread_marker = MainThreadMarker::new().unwrap();
    NSApplication::sharedApplication(main_thread_marker)
        .windows()
        .iter()
        .filter_map(|window| window.contentView())
        .find_map(|view| find_flutter_view_in(&view, &messenger, view_id))
        .ok_or_else(|| {
            NativeExtensionsError::OtherError(format!("Flutter view {view_id} not found"))
        })
}

fn find_flutter_view_in(view: &NSView, messenger: &NSObject, view_id: i64) -> Option<Id<NSView>> {
    if view.isKindOfClass(AnyClass::get("FlutterView")?) {
        return (flutter_view_id(view, messenger) == Some(view_id)).then(|| view.retain());
    }
    unsafe { view.subviews() }
        .iter()
        .find_map(|view| find_flutter_view_in(view, messenger, view_id))
}

/// Returns id of the view, `None` if the view belongs to another engine.
fn flutter_view_id(view: &NSView, messenger: &NSObject) -> Option<i64> {
    let controller_class = AnyClass::get("FlutterViewController")?;
    let mut responder = unsafe { view.nextResponder() };
    while let Some(current) = responder {
        if current.isKindOfClass(controller_class) {
            let engine: Option<Id<NSObject>> = unsafe { msg_send_id![&current, engine] };
            let engine_messenger: Option<Id<NSObject>> =
                unsafe { msg_send_id![&engine?, binaryMessenger] };
            return std::ptr::eq(&*engine_messenger?, messenger)
                .then(|| unsafe { msg_send![&current, viewIdentifier] });
        }
        responder = unsafe { current.nextResponder() };
    }
    None
}

fn with_state<F, FR, R>(this: &NSView, callback: F, default: FR) -> R
where
    F: FnOnce(Rc<PlatformDropContext>, DropTarget) -> R,
    FR: FnOnce() -> R,
{
    let state = CONTEXTS.with(|c| {
        c.borrow().iter().find_map(|context| {
            let context = context.upgrade()?;
            let target = context.drop_target(this)?;
            Some((context, target))
        })
    });
    if let Some((context, target)) = state {
        callback(context, target)
    } else {
        default()
    }
}

fn prepare_flutter() {
    unsafe {
        let mut class = class_builder_from_name("FlutterView");

        class.add_method(
            sel!(draggingEntered:),
            dragging_updated as extern "C" fn(_, _, _) -> _,
        );

        class.add_method(
            sel!(draggingUpdated:),
            dragging_updated as extern "C" fn(_, _, _) -> _,
        );

        class.add_method(
            sel!(draggingExited:),
            dragging_exited as extern "C" fn(_, _, _),
        );

        class.add_method(
            sel!(prepareForDragOperation:),
            prepare_for_drag_operation as extern "C" fn(_, _, _) -> _,
        );

        class.add_method(
            sel!(performDragOperation:),
            perform_drag_operation as extern "C" fn(_, _, _) -> _,
        );

        class.add_method(
            sel!(draggingEnded:),
            dragging_ended as extern "C" fn(_, _, _) -> _,
        );

        class.add_method(
            sel!(wantsPeriodicDraggingUpdates),
            wants_periodical_dragging_updates as extern "C" fn(_, _) -> _,
        );
    }
}

extern "C" fn dragging_updated(
    this: &NSView,
    _: Sel,
    dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
) -> NSDragOperation {
    with_state(
        this,
        |state, target| {
            state
                .dragging_updated(&target, dragging_info)
                .ok_log()
                .unwrap_or(NSDragOperation::None)
        },
        || NSDragOperation::None,
    )
}

extern "C" fn dragging_exited(
    this: &NSView,
    _: Sel,
    dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
) {
    with_state(
        this,
        |state, target| {
            state
                .dragging_exited(&target, dragging_info)
                .ok_log()
                .unwrap_or(())
        },
        || (),
    )
}

extern "C" fn prepare_for_drag_operation(
    this: &NSView,
    _: Sel,
    dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
) -> Bool {
    with_state(
        this,
        |state, target| {
            if state
                .prepare_for_drag_operation(&target, dragging_info)
                .ok_log()
                .unwrap_or(false)
            {
                Bool::YES
            } else {
                Bool::NO
            }
        },
        || Bool::NO,
    )
}

extern "C" fn perform_drag_operation(
    this: &NSView,
    _: Sel,
    dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
) -> Bool {
    with_state(
        this,
        |state, target| {
            if state
                .perform_drag_operation(&target, dragging_info)
                .ok_log()
                .unwrap_or(false)
            {
                Bool::YES
            } else {
                Bool::NO
            }
        },
        || Bool::NO,
    )
}

extern "C" fn dragging_ended(
    this: &NSView,
    _: Sel,
    dragging_info: &ProtocolObject<dyn NSDraggingInfo>,
) {
    with_state(
        this,
        |state, target| {
            state
                .dragging_ended(&target, dragging_info)
                .ok_log()
                .unwrap_or(())
        },
        || (),
    )
}

extern "C" fn wants_periodical_dragging_updates(_this: &NSView, _: Sel) -> Bool {
    Bool::NO // consistent with other platforms
}
