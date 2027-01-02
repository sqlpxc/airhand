//! Bind a file session to the account that was signed in at confirmation.
//! In particular, the SYSTEM agent never opens a path under its own token.
use std::path::PathBuf;

use airhand_proto::files::FileError;
use anyhow::Result;

#[cfg(windows)]
use super::super::user_process;

pub(super) struct Account {
    #[cfg(windows)]
    token: Option<user_process::Owned>,
    pub(super) home: PathBuf,
    pub(super) scope: [u8; 16],
}

// A machine-wide host key survives user switches and process restarts. Keep
// the actual profile path and Windows logon ID private to this process.
fn scope(home: &std::path::Path, logon: u64) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    static PROCESS: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(rand::random);
    let digest = Sha256::new()
        .chain_update(*PROCESS)
        .chain_update(logon.to_le_bytes())
        .chain_update(home.as_os_str().as_encoded_bytes())
        .finalize();
    digest[..16].try_into().unwrap()
}

#[cfg(test)]
#[test]
fn resume_scope_is_stable_only_within_one_profile_and_logon() {
    let home = std::path::Path::new("Alice");
    let original = scope(home, 1);
    assert_eq!(original, scope(home, 1));
    assert_ne!(original, scope(home, 2));
    assert_ne!(original, scope(std::path::Path::new("Bob"), 1));
}

impl Account {
    #[cfg(target_os = "macos")]
    pub(super) fn current() -> Result<Self> {
        crate::local::check_desktop_user()?;
        let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
        anyhow::ensure!(
            home.is_absolute() && home.parent().is_some(),
            "invalid home"
        );
        Ok(Self {
            scope: scope(&home, 0),
            home,
        })
    }

    #[cfg(windows)]
    pub(super) fn current() -> Result<Self> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_STATISTICS, TokenElevation,
            TokenStatistics,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
        use windows::core::PWSTR;

        let service = crate::winsvc::is_agent();
        let token = if service {
            // Bound to the agent's session. No user or no token means denial.
            user_process::user_token()?
        } else {
            crate::local::check_desktop_user()?;
            let mut handle = HANDLE::default();
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle)? };
            user_process::Owned(handle)
        };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0;
        unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of_val(&elevation) as u32,
                &mut len,
            )?;
        }
        anyhow::ensure!(elevation.TokenIsElevated == 0, "elevated file access");
        let mut stats = TOKEN_STATISTICS::default();
        unsafe {
            GetTokenInformation(
                token.0,
                TokenStatistics,
                Some((&raw mut stats).cast()),
                size_of_val(&stats) as u32,
                &mut len,
            )?;
        }
        let luid = stats.AuthenticationId;
        let logon = ((luid.HighPart as u64) << 32) | u64::from(luid.LowPart);
        let mut profile = vec![0u16; 32768];
        let mut len = profile.len() as u32;
        unsafe {
            GetUserProfileDirectoryW(token.0, Some(PWSTR(profile.as_mut_ptr())), &mut len)?;
        }
        let home = PathBuf::from(OsString::from_wide(
            profile.split(|&c| c == 0).next().unwrap(),
        ));
        anyhow::ensure!(
            home.is_absolute() && home.parent().is_some(),
            "invalid home"
        );
        Ok(Self {
            token: service.then_some(token),
            scope: scope(&home, logon),
            home,
        })
    }

    /// Only synchronous code is allowed inside this scope. The manager owns
    /// one dedicated worker, while each lazy Provider callback on a blocking
    /// pool thread establishes its own matching impersonation scope.
    pub(super) fn run<T>(&self, f: impl FnOnce() -> Result<T, FileError>) -> Result<T, FileError> {
        #[cfg(windows)]
        if let Some(token) = &self.token {
            use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
            struct Revert;
            impl Drop for Revert {
                fn drop(&mut self) {
                    // Never return a thread with an unexpected token to the pool.
                    if unsafe { RevertToSelf() }.is_err() {
                        std::process::abort();
                    }
                }
            }
            unsafe { ImpersonateLoggedOnUser(token.0) }.map_err(|_| FileError::Denied)?;
            let _scope = Revert;
            return f();
        }
        f()
    }

    #[cfg(test)]
    pub(super) fn testing(home: PathBuf) -> Self {
        Self {
            #[cfg(windows)]
            token: None,
            scope: scope(&home, 0),
            home,
        }
    }
}
