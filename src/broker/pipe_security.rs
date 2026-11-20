//! Pipe ACL: only the current user may read and write, at Medium integrity.
//!
//! The helper runs High. A default High object would refuse writes from the Medium
//! UI (no-write-up). The mandatory label pins the pipe at Medium so the UI can
//! connect, while Low integrity still cannot.

use std::io;

use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
    },
    core::PCWSTR,
};

pub struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

impl PipeSecurity {
    pub fn for_current_user() -> io::Result<Self> {
        let sid = super::identity::current_user_sid_string()?;
        // D:P = protected DACL. GRGW = generic read + write for this SID only.
        // S:(ML;;NW;;;ME) = mandatory label Medium, no-write-up.
        let labeled = format!("D:P(A;;GRGW;;;{sid})S:(ML;;NW;;;ME)");
        match Self::from_sddl(&labeled) {
            Ok(security) => Ok(security),
            Err(err) => {
                log::warn!(
                    "[broker] integrity-label SDDL was rejected ({err}); using a DACL-only descriptor"
                );
                Self::from_sddl(&format!("D:P(A;;GRGW;;;{sid})"))
            }
        }
    }

    pub(crate) fn from_sddl(sddl: &str) -> io::Result<Self> {
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(|err| io::Error::other(err.to_string()))?;
        }
        if sd.is_invalid() {
            return Err(io::Error::other("empty security descriptor"));
        }
        Ok(Self { sd })
    }

    /// Borrows the descriptor. Do not use the result after `self` is dropped.
    pub fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.is_invalid() {
            unsafe {
                LocalFree(Some(HLOCAL(self.sd.0)));
            }
            self.sd = PSECURITY_DESCRIPTOR::default();
        }
    }
}
