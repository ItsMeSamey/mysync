use std::mem;
use std::os::windows::prelude::AsRawHandle;
use std::sync::atomic::{self, AtomicBool};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_INVALID_THREAD_ID, HANDLE, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
use windows::Win32::System::Threading::{GetCurrentThreadId, GetThreadId};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostQuitMessage, PostThreadMessageW, TranslateMessage, WM_QUIT,
};
use windows::core::Result as WindowsResult;
use windows_future::AsyncActionCompletedHandler;

use crate::d3d11::{self, create_d3d_device};
use crate::frame::Frame;
use crate::graphics_capture_api::{self, GraphicsCaptureApi, InternalCaptureControl};
use crate::settings::{GraphicsCaptureItemType, Settings};
use crate::winrt::WinRT;

const fn dispatcher_queue_options() -> DispatcherQueueOptions {
    DispatcherQueueOptions {
        dwSize: mem::size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    }
}

fn run_message_loop<E>() -> Result<(), GraphicsCaptureApiError<E>> {
    let mut message = MSG::default();

    loop {
        match unsafe { GetMessageW(&mut message, None, 0, 0).0 } {
            -1 => return Err(GraphicsCaptureApiError::FailedToRunMessageLoop),
            0 => return Ok(()),
            _ => unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    }
}

fn join_capture_thread<E>(
    thread_handle: JoinHandle<Result<(), GraphicsCaptureApiError<E>>>,
) -> Result<(), CaptureControlError<E>> {
    match thread_handle.join() {
        Ok(result) => {
            result?;
            Ok(())
        }
        Err(_) => Err(CaptureControlError::FailedToJoinThread),
    }
}

#[derive(thiserror::Error, Debug)]
/// Errors that can occur while controlling a running capture session via [`CaptureControl`].
///
/// This error wraps lower-level errors from the Windows Graphics Capture pipeline, as well as
/// thread-control failures when starting/stopping the background capture thread.
pub enum CaptureControlError<E> {
    /// Joining the background capture thread failed (panic or OS-level join error).
    ///
    /// Returned by [`CaptureControl::wait`] and [`CaptureControl::stop`] if the internal thread
    /// panicked or could not be joined.
    #[error("Failed to join thread")]
    FailedToJoinThread,
    /// The [`std::thread::JoinHandle`] was already taken out of the struct (for example by calling
    /// [`CaptureControl::into_thread_handle`]) so the operation cannot proceed.
    #[error("Thread handle is taken out of the struct")]
    ThreadHandleIsTaken,
    /// Failed to post a WM_QUIT message to the capture thread to request shutdown.
    ///
    /// This can happen if the thread is no longer alive or Windows refuses the message.
    #[error("Failed to post thread message")]
    FailedToPostThreadMessage,
    /// The user-provided handler returned an error after capture stopped.
    ///
    /// This variant carries the handler's error type.
    #[error("Stopped handler error: {0}")]
    StoppedHandlerError(E),
    /// A lower-level error from the graphics capture pipeline.
    ///
    /// Wraps [`GraphicsCaptureApiError`].
    #[error("Windows capture error: {0}")]
    GraphicsCaptureApiError(#[from] GraphicsCaptureApiError<E>),
}

/// Used to control the capture session
pub struct CaptureControl<T: GraphicsCaptureApiHandler + Send + 'static, E> {
    thread_handle: Option<JoinHandle<Result<(), GraphicsCaptureApiError<E>>>>,
    halt_handle: Arc<AtomicBool>,
    stop_requested: bool,
    callback: Arc<Mutex<T>>,
}

impl<T: GraphicsCaptureApiHandler + Send + 'static, E> CaptureControl<T, E> {
    /// Constructs a new [`CaptureControl`].
    #[inline]
    #[must_use]
    pub const fn new(
        thread_handle: JoinHandle<Result<(), GraphicsCaptureApiError<E>>>,
        halt_handle: Arc<AtomicBool>,
        callback: Arc<Mutex<T>>,
    ) -> Self {
        Self { thread_handle: Some(thread_handle), halt_handle, callback, stop_requested: false }
    }

    /// Checks whether the capture thread has finished.
    #[inline]
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.thread_handle.as_ref().is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// Gets the join handle for the capture thread.
    #[inline]
    #[must_use]
    pub fn into_thread_handle(self) -> JoinHandle<Result<(), GraphicsCaptureApiError<E>>> {
        self.thread_handle.unwrap()
    }

    /// Gets the halt handle used to pause the capture thread.
    #[inline]
    #[must_use]
    pub fn halt_handle(&self) -> Arc<AtomicBool> {
        self.halt_handle.clone()
    }

    /// Gets the callback struct used to call struct methods directly.
    #[inline]
    #[must_use]
    pub fn callback(&self) -> Arc<Mutex<T>> {
        self.callback.clone()
    }

    /// Request shutdown without consuming the capture thread's join handle.
    ///
    /// Performs at most one native message-post attempt. On failure the caller
    /// retains this control and may retry or observe and join a subsequent exit.
    /// A successful request is not proof that capture or its callbacks stopped.
    ///
    /// # Errors
    /// Returns an error if the handle was taken or the running thread could not
    /// receive the shutdown request. No join ownership is lost on either error.
    pub fn request_stop(&mut self) -> Result<(), CaptureControlError<E>> {
        self.halt_handle.store(true, atomic::Ordering::Release);
        let thread_handle = self.thread_handle.as_ref()
            .ok_or(CaptureControlError::ThreadHandleIsTaken)?;
        if self.stop_requested || thread_handle.is_finished() {
            return Ok(());
        }
        let handle = HANDLE(thread_handle.as_raw_handle());
        // The owned JoinHandle keeps its OS handle valid throughout this call.
        let thread_id = unsafe { GetThreadId(handle) };
        if thread_id == 0 {
            return if thread_handle.is_finished() {
                Ok(())
            } else {
                Err(CaptureControlError::FailedToPostThreadMessage)
            };
        }
        // The message targets only the owned capture thread's message queue.
        let posted = unsafe {
            PostThreadMessageW(thread_id, WM_QUIT, WPARAM::default(), LPARAM::default())
        };
        if posted.is_ok() {
            self.stop_requested = true;
            Ok(())
        } else if thread_handle.is_finished() {
            Ok(())
        } else {
            Err(CaptureControlError::FailedToPostThreadMessage)
        }
    }

    /// Join only when the capture thread has finished; never wait for a live one.
    ///
    /// None means the live worker and its join handle remain owned here.
    /// Some contains the completed join result, including a worker failure or
    /// panic. After Some, the caller must retain that result and retire this control.
    pub fn try_join(&mut self) -> Option<Result<(), CaptureControlError<E>>> {
        let Some(thread_handle) = self.thread_handle.as_ref() else {
            return Some(Err(CaptureControlError::ThreadHandleIsTaken));
        };
        if !thread_handle.is_finished() {
            return None;
        }
        let thread_handle = self.thread_handle.take()
            .expect("the completed capture handle was present");
        Some(join_capture_thread(thread_handle))
    }

    /// Waits for the capture thread to stop.
    ///
    /// # Errors
    ///
    /// - [`CaptureControlError::FailedToJoinThread`] when joining the internal thread fails
    /// - [`CaptureControlError::ThreadHandleIsTaken`] when the thread handle was previously taken
    ///   via [`CaptureControl::into_thread_handle`]
    #[inline]
    pub fn wait(mut self) -> Result<(), CaptureControlError<E>> {
        if let Some(thread_handle) = self.thread_handle.take() {
            join_capture_thread(thread_handle)?;
        } else {
            return Err(CaptureControlError::ThreadHandleIsTaken);
        }

        Ok(())
    }

    /// Gracefully requests the capture thread to stop and waits for it to finish.
    ///
    /// This posts a WM_QUIT to the capture thread and joins it.
    ///
    /// # Errors
    ///
    /// - [`CaptureControlError::FailedToPostThreadMessage`] when posting WM_QUIT to the thread
    ///   fails and the thread is still running
    /// - [`CaptureControlError::FailedToJoinThread`] when joining the internal thread fails
    /// - [`CaptureControlError::ThreadHandleIsTaken`] when the thread handle was previously taken
    ///   via [`CaptureControl::into_thread_handle`]
    #[inline]
    pub fn stop(mut self) -> Result<(), CaptureControlError<E>> {
        self.halt_handle.store(true, atomic::Ordering::Relaxed);

        if let Some(thread_handle) = self.thread_handle.take() {
            let handle = thread_handle.as_raw_handle();
            let handle = HANDLE(handle);
            let thread_id = unsafe { GetThreadId(handle) };

            if thread_id == 0 {
                if thread_handle.is_finished() {
                    join_capture_thread(thread_handle)?;
                    return Ok(());
                }

                return Err(CaptureControlError::FailedToPostThreadMessage);
            }

            loop {
                match unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM::default(), LPARAM::default()) } {
                    Ok(()) => break,
                    Err(error) => {
                        if thread_handle.is_finished() {
                            break;
                        }

                        if error.code() != windows::core::HRESULT::from_win32(ERROR_INVALID_THREAD_ID.0) {
                            return Err(CaptureControlError::FailedToPostThreadMessage);
                        }

                        thread::yield_now();
                    }
                }
            }

            join_capture_thread(thread_handle)?;
        } else {
            return Err(CaptureControlError::ThreadHandleIsTaken);
        }

        Ok(())
    }
}


#[cfg(test)]
mod owned_control_tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct NoCapture;

    impl GraphicsCaptureApiHandler for NoCapture {
        type Flags = ();
        type Error = String;

        fn new(_context: Context<()>) -> Result<Self, String> { Ok(Self) }

        fn on_frame_arrived(&mut self, _frame: &mut Frame, _control: InternalCaptureControl)
            -> Result<(), String>
        {
            panic!("control lifecycle tests never start capture")
        }
    }

    fn owned_worker(
        job: impl FnOnce() -> Result<(), GraphicsCaptureApiError<String>> + Send + 'static,
    ) -> CaptureControl<NoCapture, String> {
        CaptureControl::new(
            thread::spawn(job), Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(NoCapture)),
        )
    }

    fn finished(control: &CaptureControl<NoCapture, String>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !control.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(control.is_finished(), "owned test worker did not finish");
    }

    #[test]
    fn live_worker_stays_owned_until_join() {
        let (release, wait) = mpsc::channel();
        let mut control = owned_worker(move || { wait.recv().unwrap(); Ok(()) });
        assert!(control.try_join().is_none());
        assert!(control.thread_handle.is_some());
        release.send(()).unwrap();
        finished(&control);
        assert!(control.request_stop().is_ok());
        assert!(control.try_join().unwrap().is_ok());
        assert!(control.thread_handle.is_none());
    }

    #[test]
    fn failed_stop_request_preserves_live_join_ownership() {
        // This owned worker never creates a Windows message queue or captures a display.
        let (release, wait) = mpsc::channel();
        let mut control = owned_worker(move || { wait.recv().unwrap(); Ok(()) });
        assert!(matches!(control.request_stop(), Err(CaptureControlError::FailedToPostThreadMessage)));
        assert!(!control.stop_requested);
        assert!(control.try_join().is_none());
        assert!(control.thread_handle.is_some());
        release.send(()).unwrap();
        finished(&control);
        assert!(control.try_join().unwrap().is_ok());
    }

    #[test]
    fn join_reports_worker_failure_after_closure() {
        let mut control = owned_worker(|| Err(GraphicsCaptureApiError::FailedToRunMessageLoop));
        finished(&control);
        assert!(matches!(control.try_join(), Some(Err(CaptureControlError::GraphicsCaptureApiError(
            GraphicsCaptureApiError::FailedToRunMessageLoop
        )))));
        assert!(control.thread_handle.is_none());
    }

    #[test]
    fn join_reports_panic_after_closure() {
        let mut control = owned_worker(|| panic!("owned test worker"));
        finished(&control);
        assert!(matches!(control.try_join(), Some(Err(CaptureControlError::FailedToJoinThread))));
        assert!(control.thread_handle.is_none());
    }
}
#[derive(thiserror::Error, Eq, PartialEq, Clone, Debug)]
/// Errors that can occur while initializing and running the Windows Graphics Capture pipeline.
pub enum GraphicsCaptureApiError<E> {
    /// Joining the worker thread failed (panic or OS-level join error).
    #[error("Failed to join thread")]
    FailedToJoinThread,
    /// Failed to initialize the Windows Runtime for multithreaded apartment.
    ///
    /// Occurs when `RoInitialize(RO_INIT_MULTITHREADED)` returns an error other than `S_FALSE`.
    #[error("Failed to initialize WinRT")]
    FailedToInitWinRT,
    /// Creating the dispatcher queue controller for the message loop failed.
    #[error("Failed to create dispatcher queue controller")]
    FailedToCreateDispatcherQueueController,
    /// Shutting down the dispatcher queue failed.
    #[error("Failed to shut down dispatcher queue")]
    FailedToShutdownDispatcherQueue,
    /// Registering the dispatcher queue completion handler failed.
    #[error("Failed to set dispatcher queue completed handler")]
    FailedToSetDispatcherQueueCompletedHandler,
    /// The Windows message loop for the capture thread failed.
    #[error("Failed to run the capture thread message loop")]
    FailedToRunMessageLoop,
    /// The free-threaded capture worker exited before publishing its control handles.
    #[error("Failed to initialize the capture thread")]
    FailedToStartCaptureThread,
    /// The provided item could not be converted into a `GraphicsCaptureItem`.
    ///
    /// This happens when
    /// [`crate::settings::TryIntoCaptureItemWithDetails::try_into_capture_item_with_details`]
    /// fails for the item passed in [`crate::settings::Settings`].
    #[error("Failed to convert item to `GraphicsCaptureItem`")]
    ItemConvertFailed,
    /// Underlying Direct3D (D3D11) error.
    ///
    /// Wraps [`crate::d3d11::Error`].
    #[error("DirectX error: {0}")]
    DirectXError(#[from] d3d11::Error),
    /// Error produced by the Windows Graphics Capture API wrapper.
    ///
    /// Wraps [`crate::graphics_capture_api::Error`].
    #[error("Graphics capture error: {0}")]
    GraphicsCaptureApiError(graphics_capture_api::Error),
    /// Error returned by the user handler when constructing it via
    /// [`GraphicsCaptureApiHandler::new`].
    #[error("New handler error: {0}")]
    NewHandlerError(E),
    /// Error returned by the user handler during frame processing via
    /// [`GraphicsCaptureApiHandler::on_frame_arrived`] or from
    /// [`GraphicsCaptureApiHandler::on_closed`].
    #[error("Frame handler error: {0}")]
    FrameHandlerError(E),
}

/// The context provided to the capture handler.
pub struct Context<Flags> {
    /// The flags that are retrieved from the settings.
    pub flags: Flags,
    /// The Direct3D device.
    pub device: ID3D11Device,
    /// The Direct3D device context.
    pub device_context: ID3D11DeviceContext,
}

/// Trait implemented by types that handle graphics capture events.
pub trait GraphicsCaptureApiHandler: Sized {
    /// The type of flags used to get the values from the settings.
    type Flags;

    /// The type of error that can occur during capture. The error will be returned from the
    /// [`CaptureControl`] and [`GraphicsCaptureApiHandler::start`] functions.
    type Error: Send + Sync;

    /// Starts the capture and takes control of the current thread.
    #[inline]
    fn start<T: TryInto<GraphicsCaptureItemType>>(
        settings: Settings<Self::Flags, T>,
    ) -> Result<(), GraphicsCaptureApiError<Self::Error>>
    where
        Self: Send + 'static,
        <Self as GraphicsCaptureApiHandler>::Flags: Send,
    {
        // Initialize WinRT
        let _winrt = WinRT::new().map_err(|_| GraphicsCaptureApiError::FailedToInitWinRT)?;

        // Create a dispatcher queue for the current thread
        let controller = unsafe {
            CreateDispatcherQueueController(dispatcher_queue_options())
                .map_err(|_| GraphicsCaptureApiError::FailedToCreateDispatcherQueueController)?
        };

        // Get current thread ID
        let thread_id = unsafe { GetCurrentThreadId() };

        // Create Direct3D device and context
        let (d3d_device, d3d_device_context) = create_d3d_device()?;

        // Start capture
        let result = Arc::new(Mutex::new(None));

        let ctx =
            Context { flags: settings.flags, device: d3d_device.clone(), device_context: d3d_device_context.clone() };

        let callback = Arc::new(Mutex::new(Self::new(ctx).map_err(GraphicsCaptureApiError::NewHandlerError)?));

        let mut capture = GraphicsCaptureApi::new(
            d3d_device,
            d3d_device_context,
            settings.item.try_into().map_err(|_| GraphicsCaptureApiError::ItemConvertFailed)?,
            callback,
            settings.cursor_capture_settings,
            settings.draw_border_settings,
            settings.secondary_window_settings,
            settings.minimum_update_interval_settings,
            settings.dirty_region_settings,
            settings.color_format,
            thread_id,
            result.clone(),
        )
        .map_err(GraphicsCaptureApiError::GraphicsCaptureApiError)?;
        capture.start_capture().map_err(GraphicsCaptureApiError::GraphicsCaptureApiError)?;

        // Message loop
        run_message_loop()?;

        // Shut down dispatcher queue
        let async_action =
            controller.ShutdownQueueAsync().map_err(|_| GraphicsCaptureApiError::FailedToShutdownDispatcherQueue)?;

        async_action
            .SetCompleted(&AsyncActionCompletedHandler::new(move |_, _| -> WindowsResult<()> {
                unsafe { PostQuitMessage(0) };
                Ok(())
            }))
            .map_err(|_| GraphicsCaptureApiError::FailedToSetDispatcherQueueCompletedHandler)?;

        // Final message loop
        run_message_loop()?;

        // Stop capture
        capture.stop_capture();

        // Check handler result
        let result = result.lock().take();
        if let Some(e) = result {
            return Err(GraphicsCaptureApiError::FrameHandlerError(e));
        }

        Ok(())
    }

    /// Starts the capture without taking control of the current thread.
    #[inline]
    fn start_free_threaded<T: TryInto<GraphicsCaptureItemType> + Send + 'static>(
        settings: Settings<Self::Flags, T>,
    ) -> Result<CaptureControl<Self, Self::Error>, GraphicsCaptureApiError<Self::Error>>
    where
        Self: Send + 'static,
        <Self as GraphicsCaptureApiHandler>::Flags: Send,
    {
        let (halt_sender, halt_receiver) = mpsc::channel::<Arc<AtomicBool>>();
        let (callback_sender, callback_receiver) = mpsc::channel::<Arc<Mutex<Self>>>();

        let thread_handle = thread::spawn(move || -> Result<(), GraphicsCaptureApiError<Self::Error>> {
            // Initialize WinRT
            let _winrt = WinRT::new().map_err(|_| GraphicsCaptureApiError::FailedToInitWinRT)?;

            // Create a dispatcher queue for the current thread
            let controller = unsafe {
                CreateDispatcherQueueController(dispatcher_queue_options())
                    .map_err(|_| GraphicsCaptureApiError::FailedToCreateDispatcherQueueController)?
            };

            // Get current thread ID
            let thread_id = unsafe { GetCurrentThreadId() };

            // Create direct3d device and context
            let (d3d_device, d3d_device_context) = create_d3d_device()?;

            // Start capture
            let result = Arc::new(Mutex::new(None));

            let ctx = Context {
                flags: settings.flags,
                device: d3d_device.clone(),
                device_context: d3d_device_context.clone(),
            };

            let callback = Arc::new(Mutex::new(Self::new(ctx).map_err(GraphicsCaptureApiError::NewHandlerError)?));

            let mut capture = GraphicsCaptureApi::new(
                d3d_device,
                d3d_device_context,
                settings.item.try_into().map_err(|_| GraphicsCaptureApiError::ItemConvertFailed)?,
                callback.clone(),
                settings.cursor_capture_settings,
                settings.draw_border_settings,
                settings.secondary_window_settings,
                settings.minimum_update_interval_settings,
                settings.dirty_region_settings,
                settings.color_format,
                thread_id,
                result.clone(),
            )
            .map_err(GraphicsCaptureApiError::GraphicsCaptureApiError)?;

            capture.start_capture().map_err(GraphicsCaptureApiError::GraphicsCaptureApiError)?;

            // Send halt handle
            let halt_handle = capture.halt_handle();
            halt_sender.send(halt_handle).map_err(|_| GraphicsCaptureApiError::FailedToStartCaptureThread)?;

            // Send callback
            callback_sender.send(callback).map_err(|_| GraphicsCaptureApiError::FailedToStartCaptureThread)?;

            // Message loop
            run_message_loop()?;

            // Shutdown dispatcher queue
            let async_action = controller
                .ShutdownQueueAsync()
                .map_err(|_| GraphicsCaptureApiError::FailedToShutdownDispatcherQueue)?;

            let shutdown_complete = Arc::new(AtomicBool::new(false));
            let completed = shutdown_complete.clone();
            async_action
                .SetCompleted(&AsyncActionCompletedHandler::new(move |_, _| -> Result<(), windows::core::Error> {
                    completed.store(true, atomic::Ordering::Release);
                    unsafe { PostQuitMessage(0) };
                    Ok(())
                }))
                .map_err(|_| GraphicsCaptureApiError::FailedToSetDispatcherQueueCompletedHandler)?;

            // Final message loop
            // A source-close or repeated shutdown message is not dispatcher completion.
            while !shutdown_complete.load(atomic::Ordering::Acquire) {
                run_message_loop()?;
            }
            async_action.GetResults()
                .map_err(|_| GraphicsCaptureApiError::FailedToShutdownDispatcherQueue)?;

            // Stop capture
            capture.stop_capture();

            // Check handler result
            let result = result.lock().take();
            if let Some(e) = result {
                return Err(GraphicsCaptureApiError::FrameHandlerError(e));
            }

            Ok(())
        });

        let Ok(halt_handle) = halt_receiver.recv() else {
            match thread_handle.join() {
                Ok(Err(error)) => return Err(error),
                Ok(Ok(())) => return Err(GraphicsCaptureApiError::FailedToStartCaptureThread),
                Err(_) => {
                    return Err(GraphicsCaptureApiError::FailedToJoinThread);
                }
            }
        };

        let Ok(callback) = callback_receiver.recv() else {
            match thread_handle.join() {
                Ok(Err(error)) => return Err(error),
                Ok(Ok(())) => return Err(GraphicsCaptureApiError::FailedToStartCaptureThread),
                Err(_) => {
                    return Err(GraphicsCaptureApiError::FailedToJoinThread);
                }
            }
        };

        Ok(CaptureControl::new(thread_handle, halt_handle, callback))
    }

    /// Function that will be called to create the struct. The flags can be
    /// passed from settings.
    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error>;

    /// Called every time a new frame is available.
    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error>;

    /// Optional handler called when the capture item (usually a window) closes.
    #[inline]
    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
