//! 用 macOS 账户密码做认证：通过 PAM 在本机校验，不保存也不转发密码。
//!
//! 只在 macOS 上编译；其他平台提供恒为失败的空实现，保证 workspace 能跨平台构建。
//!
//! 为什么用 PAM 而不是自己读 shadow：macOS 的账户凭据由 opendirectory 管理，
//! SecureToken 账户还要经过密钥派生，只有系统认证栈能正确校验。

#[cfg(not(target_os = "macos"))]
pub fn authenticate(_username: &str, _password: &str) -> Result<bool, String> {
    Err("账户认证只在 macOS 上可用".to_owned())
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::ptr;
    use std::sync::OnceLock;

    const PAM_SUCCESS: c_int = 0;
    const PAM_PROMPT_ECHO_OFF: c_int = 1;
    const PAM_PROMPT_ECHO_ON: c_int = 2;
    /// 依次尝试的 PAM 服务名。
    ///
    /// 实测（macOS 26）：`checkpw` 与 `screensaver` 的 auth 栈不会调用会话函数，
    /// 直接失败；只有 `login` 会正常索取密码。所以 `login` 必须排在第一位，
    /// 且某个服务失败后要继续尝试下一个，不能提前返回。
    const SERVICES: [&str; 2] = ["login", "checkpw"];

    type PamHandle = *mut c_void;
    type ConvFn = unsafe extern "C" fn(
        count: c_int,
        messages: *mut *const PamMessage,
        responses: *mut *mut PamResponse,
        data: *mut c_void,
    ) -> c_int;

    #[repr(C)]
    struct PamMessage {
        msg_style: c_int,
        msg: *const c_char,
    }

    #[repr(C)]
    struct PamResponse {
        resp: *mut c_char,
        resp_retcode: c_int,
    }

    #[repr(C)]
    struct PamConv {
        conv: Option<ConvFn>,
        appdata_ptr: *mut c_void,
    }

    struct Context {
        username: CString,
        password: CString,
    }

    struct Api {
        pam_start: unsafe extern "C" fn(
            *const c_char,
            *const c_char,
            *const PamConv,
            *mut PamHandle,
        ) -> c_int,
        pam_authenticate: unsafe extern "C" fn(PamHandle, c_int) -> c_int,
        pam_end: unsafe extern "C" fn(PamHandle, c_int) -> c_int,
    }

    unsafe fn load() -> Result<&'static Api, String> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        let api = API.get_or_init(|| {
            let library = dlopen(c"libpam.2.dylib".as_ptr(), RTLD_NOW);
            if library.is_null() {
                return Err("无法加载 libpam".to_owned());
            }
            let start = dlsym(library, c"pam_start".as_ptr());
            let authenticate = dlsym(library, c"pam_authenticate".as_ptr());
            let end = dlsym(library, c"pam_end".as_ptr());
            if start.is_null() || authenticate.is_null() || end.is_null() {
                return Err("libpam 缺少需要的符号".to_owned());
            }
            Ok(Api {
                pam_start: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(
                        *const c_char,
                        *const c_char,
                        *const PamConv,
                        *mut PamHandle,
                    ) -> c_int,
                >(start),
                pam_authenticate: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(PamHandle, c_int) -> c_int,
                >(authenticate),
                pam_end: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(PamHandle, c_int) -> c_int,
                >(end),
            })
        });
        match api {
            Ok(api) => Ok(api),
            Err(error) => Err(error.clone()),
        }
    }

    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn malloc(size: usize) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    /// PAM 会自己 free 这些字符串，所以必须用 malloc 分配。
    unsafe fn duplicate(text: &CString) -> *mut c_char {
        let bytes = text.as_bytes_with_nul();
        let buffer = malloc(bytes.len()) as *mut u8;
        if buffer.is_null() {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
        buffer as *mut c_char
    }

    unsafe extern "C" fn conversation(
        count: c_int,
        messages: *mut *const PamMessage,
        responses: *mut *mut PamResponse,
        data: *mut c_void,
    ) -> c_int {
        if count <= 0 || messages.is_null() || responses.is_null() || data.is_null() {
            return 19; // PAM_CONV_ERR
        }
        let context = &*(data as *const Context);
        // 契约：应答数组必须由会话函数 malloc 出来再赋给 *responses。
        // 直接写 PAM 传进来的空指针会让它读到无效内存，表现为"密码永远不对"。
        let array = malloc(std::mem::size_of::<PamResponse>() * count as usize) as *mut PamResponse;
        if array.is_null() {
            return 19; // PAM_CONV_ERR
        }
        for index in 0..count as usize {
            let slot = array.add(index);
            let message = *messages.add(index);
            let answer = if message.is_null() {
                ptr::null_mut()
            } else {
                match (*message).msg_style {
                    PAM_PROMPT_ECHO_OFF => duplicate(&context.password),
                    PAM_PROMPT_ECHO_ON => duplicate(&context.username),
                    _ => ptr::null_mut(),
                }
            };
            ptr::write(
                slot,
                PamResponse {
                    resp: answer,
                    resp_retcode: 0,
                },
            );
        }
        *responses = array;
        if std::env::var_os("WMR_PAM_DEBUG").is_some() {
            let styles: Vec<c_int> = (0..count as usize)
                .map(|i| {
                    let message = *messages.add(i);
                    if message.is_null() {
                        -1
                    } else {
                        (*message).msg_style
                    }
                })
                .collect();
            eprintln!("[pam] 应答提示 {count} 个，类型 {styles:?}");
        }
        PAM_SUCCESS
    }

    pub fn authenticate(username: &str, password: &str) -> Result<bool, String> {
        if username.is_empty() || password.is_empty() {
            return Ok(false);
        }
        let api = unsafe { load()? };
        let user = CString::new(username).map_err(|_| "用户名包含非法字符".to_owned())?;
        let pass = CString::new(password).map_err(|_| "密码包含非法字符".to_owned())?;
        let context = Context {
            username: user.clone(),
            password: pass,
        };
        let conv = PamConv {
            conv: Some(conversation),
            appdata_ptr: &context as *const Context as *mut c_void,
        };

        let mut last_error = String::new();
        let mut started = false;
        for service in SERVICES {
            let service = CString::new(service).expect("服务名固定");
            let mut handle: PamHandle = ptr::null_mut();
            let status = unsafe {
                (api.pam_start)(
                    service.as_ptr(),
                    user.as_ptr(),
                    &conv,
                    &mut handle as *mut PamHandle,
                )
            };
            if status != PAM_SUCCESS || handle.is_null() {
                last_error = format!("pam_start 失败：{status}");
                continue;
            }
            started = true;
            let result = unsafe { (api.pam_authenticate)(handle, 0) };
            unsafe {
                (api.pam_end)(handle, result);
            }
            if result == PAM_SUCCESS {
                return Ok(true);
            }
            // 诊断：只记录服务名和返回码，绝不记录用户名或密码。
            eprintln!("[pam] 服务 {service:?} 拒绝，返回码 {result}");
            last_error = format!("服务 {service:?} 返回 {result}");
            // 继续尝试下一个服务：不同 macOS 版本上可用的服务不一样。
        }
        // 服务能正常启动、只是拒绝了这组凭据 —— 这是明确的"密码不对"。
        // 只有连一个服务都起不来时，才是后端不可用。
        if started {
            Ok(false)
        } else {
            Err(last_error)
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::authenticate;

#[cfg(test)]
mod tests {
    #[test]
    fn empty_credentials_never_authenticate() {
        // 空输入必须直接失败，且不能真的去调用认证栈。
        assert!(!super::authenticate("", "").unwrap_or(false));
        assert!(!super::authenticate("someone", "").unwrap_or(false));
    }

    /// 对真实存在的账户用必然错误的密码，确认 PAM 返回的是"密码错"而不是"后端不可用"。
    /// 只在显式设置 WMR_TEST_REAL_USER 时运行，避免在别人机器上误触账户锁定策略。
    #[cfg(target_os = "macos")]
    #[test]
    fn real_user_with_wrong_password_is_auth_error_not_backend_error() {
        let Some(user) = std::env::var_os("WMR_TEST_REAL_USER") else {
            return;
        };
        let user = user.to_string_lossy().into_owned();
        let result = super::authenticate(&user, "wmr-definitely-wrong-password-9xq");
        assert_eq!(
            result,
            Ok(false),
            "真实账户 + 错密码应干净地返回拒绝：{result:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unknown_user_is_rejected_without_touching_real_account() {
        // 用不存在的账户验证调用链能跑通；不碰真实账户，避免影响密码策略。
        let result = super::authenticate("wmr-no-such-user-42", "definitely-wrong-password");
        match result {
            Ok(false) => {}
            Ok(true) => panic!("不存在的用户不可能认证成功"),
            Err(error) => panic!("PAM 调用链不可用：{error}"),
        }
    }
}
