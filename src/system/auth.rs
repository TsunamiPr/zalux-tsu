//! Xác thực theo yêu cầu của người dùng. Lỗi, huỷ hoặc thiếu dịch vụ đều giữ khoá.
pub trait NativeAuth {
    fn verify(self) -> bool;
}

pub struct SystemAuth {
    #[cfg(target_os = "windows")]
    hwnd: isize,
}

impl SystemAuth {
    /// Chụp HWND ngay trên luồng giao diện trước khi chuyển tác vụ sang worker.
    pub fn capture() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            hwnd: unsafe {
                windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow().0 as isize
            },
        }
    }
}

#[cfg(target_os = "windows")]
impl NativeAuth for SystemAuth {
    fn verify(self) -> bool {
        use windows::core::{factory, HSTRING};
        use windows::Security::Credentials::UI::{
            UserConsentVerificationResult, UserConsentVerifier,
        };
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::WinRT::{
            IUserConsentVerifierInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
        };
        use windows_future::IAsyncOperation;

        if self.hwnd == 0 || unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
            return false;
        }
        // Dùng API desktop có cửa sổ cha. Chờ kết quả trên cùng worker đã khởi tạo WinRT.
        let result = factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
            .and_then(|verifier| unsafe {
                verifier.RequestVerificationForWindowAsync::<IAsyncOperation<UserConsentVerificationResult>>(
                    HWND(self.hwnd as *mut _), &HSTRING::from("Zalux"),
                )
            })
            .and_then(|operation| operation.join());
        unsafe { RoUninitialize() };
        matches!(result, Ok(UserConsentVerificationResult::Verified))
    }
}

#[cfg(target_os = "macos")]
impl NativeAuth for SystemAuth {
    fn verify(self) -> bool {
        use block2::RcBlock;
        use objc2::runtime::Bool;
        use objc2_foundation::{NSError, NSString};
        use objc2_local_authentication::{LAContext, LAPolicy};

        // Mỗi lần mở khoá dùng một LAContext mới, chỉ nhận kết quả từ callback này.
        let context = unsafe { LAContext::new() };
        let policy = LAPolicy::DeviceOwnerAuthentication;
        if unsafe { context.canEvaluatePolicy_error(policy) }.is_err() {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let reply = RcBlock::new(move |ok: Bool, _: *mut NSError| {
            let _ = tx.send(ok.as_bool());
        });
        unsafe {
            context.evaluatePolicy_localizedReason_reply(
                policy,
                &NSString::from_str("Unlock Zalux"),
                &reply,
            );
        }
        let ok = rx
            .recv_timeout(std::time::Duration::from_secs(90))
            .unwrap_or(false);
        unsafe { context.invalidate() };
        ok
    }
}

#[cfg(target_os = "linux")]
impl NativeAuth for SystemAuth {
    fn verify(self) -> bool {
        zbus::block_on(polkit()).unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
async fn polkit() -> zbus::Result<bool> {
    use std::collections::HashMap;
    use zbus::{Connection, Proxy, Variant};

    let bus = Connection::system().await?;
    let Some(name) = bus.unique_name() else {
        return Ok(false);
    };
    let proxy = Proxy::new(
        &bus,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )
    .await?;
    let subject = (
        "system-bus-name",
        HashMap::from([("name", Variant::new(name.as_str()))]),
    );
    let details = HashMap::<&str, &str>::new();
    let check = async |flags: u32| -> zbus::Result<(bool, bool, HashMap<String, String>)> {
        proxy
            .call(
                "CheckAuthorization",
                &(&subject, "io.zalux.ZaluxR.unlock", &details, flags, ""),
            )
            .await
    };
    // Nếu policy cục bộ tự cấp quyền mà không yêu cầu xác thực thì chỉ cho nhập PIN.
    if !matches!(check(0).await?, (false, true, _)) {
        return Ok(false);
    }
    Ok(matches!(check(1).await?, (true, false, _)))
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
impl NativeAuth for SystemAuth {
    fn verify(self) -> bool {
        false
    }
}
