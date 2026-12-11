//! 控制端按被控端的端到端公钥保存解锁密码。

use anyhow::{Result, ensure};

pub(crate) fn supported() -> bool {
    #[cfg(target_os = "linux")]
    return imp::supported();
    #[cfg(not(target_os = "linux"))]
    cfg!(any(windows, target_os = "macos"))
}

pub(crate) fn stored(key: &str) -> Result<bool> {
    validate_key(key)?;
    imp::stored(key)
}

pub(crate) fn load(key: &str) -> Result<Option<String>> {
    validate_key(key)?;
    imp::load(key)
}

pub(crate) fn save(key: &str, password: &str) -> Result<()> {
    validate_key(key)?;
    ensure!(
        !password.is_empty() && password.len() <= 1024 && !password.contains('\0'),
        "invalid unlock password"
    );
    imp::save(key, password)
}

pub(crate) fn remove(key: &str) -> Result<()> {
    validate_key(key)?;
    imp::remove(key)
}

fn validate_key(key: &str) -> Result<()> {
    ensure!(
        key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid host public key"
    );
    Ok(())
}

#[cfg(windows)]
mod imp {
    use std::ptr::{NonNull, null_mut};

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::ERROR_NOT_FOUND;
    use windows::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    };
    use windows::core::{PCWSTR, PWSTR};
    use zeroize::Zeroize;

    fn target(key: &str) -> Vec<u16> {
        format!("app.airhand.client/auto-unlock/{key}")
            .encode_utf16()
            .chain([0])
            .collect()
    }

    struct Credential(NonNull<CREDENTIALW>);

    impl Drop for Credential {
        fn drop(&mut self) {
            unsafe {
                let data = self.0.as_ref();
                if data.CredentialBlobSize != 0 && !data.CredentialBlob.is_null() {
                    std::slice::from_raw_parts_mut(
                        data.CredentialBlob,
                        data.CredentialBlobSize as usize,
                    )
                    .zeroize();
                }
                CredFree(self.0.as_ptr().cast());
            }
        }
    }

    fn read(key: &str) -> Result<Option<Credential>> {
        let target = target(key);
        let mut result = null_mut();
        match unsafe {
            CredReadW(
                PCWSTR(target.as_ptr()),
                CRED_TYPE_GENERIC,
                None,
                &mut result,
            )
        } {
            Ok(()) => {
                let pointer =
                    NonNull::new(result).context("Credential Manager returned no credential")?;
                Ok(Some(Credential(pointer)))
            }
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
            Err(e) => Err(e).context("could not read unlock credential from Credential Manager"),
        }
    }

    pub(super) fn stored(key: &str) -> Result<bool> {
        Ok(read(key)?.is_some())
    }

    pub(super) fn load(key: &str) -> Result<Option<String>> {
        let Some(credential) = read(key)? else {
            return Ok(None);
        };
        let data = unsafe { credential.0.as_ref() };
        anyhow::ensure!(
            data.CredentialBlobSize != 0 && !data.CredentialBlob.is_null(),
            "Credential Manager returned an empty unlock credential"
        );
        let bytes = unsafe {
            std::slice::from_raw_parts(data.CredentialBlob, data.CredentialBlobSize as usize)
        };
        Ok(Some(std::str::from_utf8(bytes)?.to_owned()))
    }

    pub(super) fn save(key: &str, password: &str) -> Result<()> {
        let mut target = target(key);
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            CredentialBlobSize: password.len() as u32,
            CredentialBlob: password.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // CredWriteW copies the credential and does not modify its fields or data.
        unsafe { CredWriteW(&credential, 0) }
            .context("could not save unlock credential in Credential Manager")
    }

    pub(super) fn remove(key: &str) -> Result<()> {
        let target = target(key);
        match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
            Err(e) => Err(e).context("could not delete unlock credential from Credential Manager"),
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ptr::{NonNull, null_mut};

    use anyhow::{Context, Result, bail};
    use objc2_core_foundation::{
        CFBoolean, CFData, CFDictionary, CFMutableDictionary, CFRetained, CFString, CFType,
    };

    const SERVICE: &str = "app.airhand.client.auto-unlock";
    const DUPLICATE_ITEM: i32 = -25299;
    const ITEM_NOT_FOUND: i32 = -25300;
    type Attributes = CFDictionary<CFString, CFType>;
    type Query = CFMutableDictionary<CFString, CFType>;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: &'static CFString;
        static kSecClassGenericPassword: &'static CFString;
        static kSecAttrService: &'static CFString;
        static kSecAttrAccount: &'static CFString;
        static kSecValueData: &'static CFString;
        static kSecReturnAttributes: &'static CFString;
        static kSecReturnData: &'static CFString;
        static kSecUseAuthenticationUI: &'static CFString;
        static kSecUseAuthenticationUIFail: &'static CFString;

        fn SecItemCopyMatching(query: &Attributes, result: *mut *mut CFType) -> i32;
        fn SecItemAdd(attributes: &Attributes, result: *mut *mut CFType) -> i32;
        fn SecItemUpdate(query: &Attributes, changes: &Attributes) -> i32;
        fn SecItemDelete(query: &Attributes) -> i32;
    }

    fn query(key: &str) -> CFRetained<Query> {
        let query = Query::empty();
        unsafe {
            query.set(kSecClass, kSecClassGenericPassword.as_ref());
            query.set(kSecAttrService, CFString::from_str(SERVICE).as_ref());
            query.set(kSecAttrAccount, CFString::from_str(key).as_ref());
        }
        query
    }

    pub(super) fn stored(key: &str) -> Result<bool> {
        let query = query(key);
        let mut result = null_mut();
        let status = unsafe {
            query.set(kSecReturnAttributes, CFBoolean::new(true).as_ref());
            SecItemCopyMatching(&query, &mut result)
        };
        match status {
            0 => {
                if let Some(ptr) = NonNull::new(result) {
                    drop(unsafe { CFRetained::from_raw(ptr) });
                }
                Ok(true)
            }
            ITEM_NOT_FOUND => Ok(false),
            status => bail!("could not find unlock credential in Keychain (OSStatus {status})"),
        }
    }

    pub(super) fn load(key: &str) -> Result<Option<String>> {
        let query = query(key);
        let mut result = null_mut();
        let status = unsafe {
            query.set(kSecReturnData, CFBoolean::new(true).as_ref());
            // Connecting to a host should not open a local Keychain authorization dialog.
            query.set(
                kSecUseAuthenticationUI,
                kSecUseAuthenticationUIFail.as_ref(),
            );
            SecItemCopyMatching(&query, &mut result)
        };
        match status {
            0 => {
                let ptr = NonNull::new(result).context("Keychain returned no unlock credential")?;
                let value = unsafe { CFRetained::from_raw(ptr) };
                let data = value
                    .downcast::<CFData>()
                    .ok()
                    .context("invalid Keychain credential")?;
                Ok(Some(
                    String::from_utf8(data.to_vec()).context("invalid unlock credential")?,
                ))
            }
            ITEM_NOT_FOUND => Ok(None),
            status => bail!("could not read unlock credential from Keychain (OSStatus {status})"),
        }
    }

    pub(super) fn save(key: &str, password: &str) -> Result<()> {
        let entry = query(key);
        let secret = CFData::from_bytes(password.as_bytes());
        let mut status = unsafe {
            entry.set(kSecValueData, secret.as_ref());
            SecItemAdd(&entry, null_mut())
        };
        if status == DUPLICATE_ITEM {
            let query = query(key);
            let changes = Query::empty();
            status = unsafe {
                changes.set(kSecValueData, secret.as_ref());
                SecItemUpdate(&query, &changes)
            };
        }
        if status != 0 {
            bail!("could not save unlock credential in Keychain (OSStatus {status})");
        }
        Ok(())
    }

    pub(super) fn remove(key: &str) -> Result<()> {
        let query = query(key);
        match unsafe { SecItemDelete(&query) } {
            0 | ITEM_NOT_FOUND => Ok(()),
            status => bail!("could not delete unlock credential from Keychain (OSStatus {status})"),
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
    use std::ptr::{NonNull, null, null_mut};
    use std::sync::LazyLock;

    use anyhow::{Context, Result, bail, ensure};
    use glib::ffi::{
        GError, GHashTable, GList, g_error_free, g_free, g_hash_table_insert, g_hash_table_new,
        g_hash_table_unref, g_list_free_full, g_str_equal, g_str_hash,
    };

    // libsecret 保持为运行时可选依赖。此处不使用需要解锁钥匙串的搜索选项。
    const SEARCH_ALL: c_uint = 2;
    const LOAD_SECRETS: c_uint = 8;
    type ErrorOut = *mut *mut GError;

    struct SecretService {
        read_alias:
            unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, ErrorOut) -> *mut c_char,
        search: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            *mut GHashTable,
            c_uint,
            *mut c_void,
            ErrorOut,
        ) -> *mut GList,
        store: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            *mut GHashTable,
            *const c_char,
            *const c_char,
            *mut c_void,
            *mut c_void,
            ErrorOut,
        ) -> c_int,
        delete: unsafe extern "C" fn(*mut c_void, *mut c_void, ErrorOut) -> c_int,
        item_secret: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        value_new: unsafe extern "C" fn(*const c_char, isize, *const c_char) -> *mut c_void,
        value_text: unsafe extern "C" fn(*mut c_void) -> *const c_char,
        value_unref: unsafe extern "C" fn(*mut c_void),
    }

    static SECRET_SERVICE: LazyLock<Option<SecretService>> = LazyLock::new(SecretService::open);

    impl SecretService {
        fn open() -> Option<Self> {
            struct Library(NonNull<c_void>);
            impl Drop for Library {
                fn drop(&mut self) {
                    unsafe { libc::dlclose(self.0.as_ptr()) };
                }
            }
            let library = Library(NonNull::new(unsafe {
                libc::dlopen(
                    c"libsecret-1.so.0".as_ptr(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                )
            })?);
            macro_rules! symbol {
                ($name:literal) => {{
                    let name = concat!($name, "\0");
                    let pointer = unsafe { libc::dlsym(library.0.as_ptr(), name.as_ptr().cast()) };
                    let pointer = NonNull::new(pointer)?;
                    // 每个字段的签名与 libsecret 导出的同名函数一致。
                    unsafe { std::mem::transmute(pointer.as_ptr()) }
                }};
            }
            let service = Self {
                read_alias: symbol!("secret_service_read_alias_dbus_path_sync"),
                search: symbol!("secret_service_search_sync"),
                store: symbol!("secret_service_store_sync"),
                delete: symbol!("secret_item_delete_sync"),
                item_secret: symbol!("secret_item_get_secret"),
                value_new: symbol!("secret_value_new"),
                value_text: symbol!("secret_value_get_text"),
                value_unref: symbol!("secret_value_unref"),
            };
            // libsecret 会注册 GObject 类型，进程退出前保持库加载。
            std::mem::forget(library);
            Some(service)
        }
    }

    // key 字符串与哈希表一同持有，表中的指针在 libsecret 调用期间有效。
    struct Attributes {
        table: *mut GHashTable,
        _key: CString,
    }

    impl Attributes {
        fn new(key: &str) -> Result<Self> {
            let key = CString::new(key)?;
            let table = unsafe {
                let table = g_hash_table_new(Some(g_str_hash), Some(g_str_equal));
                g_hash_table_insert(
                    table,
                    c"app.airhand.client.auto-unlock".as_ptr().cast_mut().cast(),
                    key.as_ptr().cast_mut().cast(),
                );
                table
            };
            Ok(Self { table, _key: key })
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            unsafe { g_hash_table_unref(self.table) };
        }
    }

    struct Items(*mut GList);

    impl Drop for Items {
        fn drop(&mut self) {
            unsafe extern "C" fn release(item: *mut c_void) {
                unsafe { glib::gobject_ffi::g_object_unref(item.cast()) }
            }
            unsafe { g_list_free_full(self.0, Some(release)) };
        }
    }

    struct Value<'a> {
        service: &'a SecretService,
        value: NonNull<c_void>,
    }

    impl Drop for Value<'_> {
        fn drop(&mut self) {
            unsafe { (self.service.value_unref)(self.value.as_ptr()) };
        }
    }

    fn service() -> Result<&'static SecretService> {
        SECRET_SERVICE.as_ref().context("libsecret is unavailable")
    }

    fn call<T>(operation: &str, run: impl FnOnce(ErrorOut) -> T) -> Result<T> {
        let mut error = null_mut();
        let result = run(&mut error);
        if let Some(error) = NonNull::new(error) {
            let code = unsafe { error.as_ref().code };
            unsafe { g_error_free(error.as_ptr()) };
            bail!("Secret Service could not {operation} (error {code})");
        }
        Ok(result)
    }

    pub(super) fn supported() -> bool {
        let Ok(service) = service() else {
            return false;
        };
        call("read the default collection alias", |error| unsafe {
            let path = (service.read_alias)(null_mut(), c"default".as_ptr(), null_mut(), error);
            g_free(path.cast());
        })
        .is_ok()
    }

    fn search(service: &SecretService, key: &str, flags: c_uint) -> Result<Items> {
        let attributes = Attributes::new(key)?;
        call("find the unlock credential", |error| unsafe {
            Items((service.search)(
                null_mut(),
                null(),
                attributes.table,
                flags,
                null_mut(),
                error,
            ))
        })
    }

    pub(super) fn stored(key: &str) -> Result<bool> {
        Ok(!search(service()?, key, 0)?.0.is_null())
    }

    pub(super) fn load(key: &str) -> Result<Option<String>> {
        let service = service()?;
        let items = search(service, key, LOAD_SECRETS)?;
        let Some(item) = NonNull::new(items.0) else {
            return Ok(None);
        };
        let value = NonNull::new(unsafe { (service.item_secret)(item.as_ref().data) })
            .context("unlock credential in Secret Service is locked or unavailable")?;
        let value = Value { service, value };
        let text = unsafe { (service.value_text)(value.value.as_ptr()) };
        ensure!(!text.is_null(), "invalid unlock credential");
        Ok(Some(unsafe { CStr::from_ptr(text) }.to_str()?.to_owned()))
    }

    pub(super) fn save(key: &str, password: &str) -> Result<()> {
        let service = service()?;
        let attributes = Attributes::new(key)?;
        let value = NonNull::new(unsafe {
            (service.value_new)(
                password.as_ptr().cast(),
                password.len() as isize,
                c"text/plain".as_ptr(),
            )
        })
        .context("Secret Service could not create the unlock credential")?;
        let value = Value { service, value };
        let saved = call("save the unlock credential", |error| unsafe {
            (service.store)(
                null_mut(),
                null(),
                attributes.table,
                null(),
                c"Airhand automatic unlock".as_ptr(),
                value.value.as_ptr(),
                null_mut(),
                error,
            )
        })?;
        ensure!(
            saved != 0,
            "Secret Service could not save the unlock credential"
        );
        Ok(())
    }

    pub(super) fn remove(key: &str) -> Result<()> {
        let service = service()?;
        let items = search(service, key, SEARCH_ALL)?;
        let mut next = items.0;
        while let Some(item) = NonNull::new(next) {
            let item = unsafe { item.as_ref() };
            let removed = call("delete the unlock credential", |error| unsafe {
                (service.delete)(item.data, null_mut(), error)
            })?;
            ensure!(
                removed != 0,
                "Secret Service could not delete the unlock credential"
            );
            next = item.next;
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod imp {
    use anyhow::{Result, bail};

    pub(super) fn stored(_: &str) -> Result<bool> {
        bail!("credential storage is unavailable")
    }

    pub(super) fn load(_: &str) -> Result<Option<String>> {
        bail!("credential storage is unavailable")
    }

    pub(super) fn save(_: &str, _: &str) -> Result<()> {
        bail!("credential storage is unavailable")
    }

    pub(super) fn remove(_: &str) -> Result<()> {
        bail!("credential storage is unavailable")
    }
}
