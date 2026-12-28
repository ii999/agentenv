//! Native account verification in an ephemeral, GitHub-hosted Windows VM.
//! Generate the fixture in memory so the password never crosses a process
//! boundary in argv, the environment, a file or the test output.
use super::*;
use data_encoding::HEXLOWER;
use windows::core::PWSTR;
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::NetworkManagement::NetManagement::{
    NetApiBufferFree, NetUserAdd, NetUserDel, NetUserGetInfo, UF_SCRIPT, USER_INFO_1, USER_INFO_23,
    USER_PRIV_USER,
};
use windows::Win32::Security::Authentication::Identity::LsaLookupAuthenticationPackage;
use windows::Win32::Security::Credentials::{
    CredPackAuthenticationBufferW, CRED_PACK_PROTECTED_CREDENTIALS,
};
use windows::Win32::System::Com::CoTaskMemAlloc;
use zeroize::Zeroizing;

struct Fixture(Vec<u16>);

impl Fixture {
    fn create(password: &mut [u16]) -> Self {
        let mut suffix = [0; 6];
        getrandom::fill(&mut suffix).unwrap();
        let mut name: Vec<_> = format!("ae-{}", HEXLOWER.encode(&suffix))
            .encode_utf16()
            .chain([0])
            .collect();
        let account = USER_INFO_1 {
            usri1_name: PWSTR(name.as_mut_ptr()),
            usri1_password: PWSTR(password.as_mut_ptr()),
            usri1_priv: USER_PRIV_USER,
            usri1_flags: UF_SCRIPT,
            ..Default::default()
        };
        // SAFETY: the level-1 record borrows terminated buffers for this
        // call. Create the cleanup guard only after successful creation.
        let result = unsafe { NetUserAdd(None, 1, std::ptr::from_ref(&account).cast(), None) };
        assert_eq!(result, 0, "could not create the temporary local user");
        Self(name)
    }

    fn matches(&self, user: &User) -> bool {
        let mut info = null_mut();
        // SAFETY: the level-23 response owns its SID through NetApiBufferFree.
        unsafe {
            let status = NetUserGetInfo(None, PCWSTR(self.0.as_ptr()), 23, &mut info);
            assert_eq!(status, 0);
            let sid = (*info.cast::<USER_INFO_23>()).usri23_user_sid;
            let matches = EqualSid(sid, user.token.User.Sid).is_ok();
            assert_eq!(NetApiBufferFree(Some(info.cast())), 0);
            matches
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: this name belongs to the local account just created above.
        let status = unsafe { NetUserDel(None, PCWSTR(self.0.as_ptr())) };
        if status != 0 {
            eprintln!("Could not delete the temporary local user (Windows status {status}).");
            if !std::thread::panicking() {
                panic!("temporary user cleanup failed");
            }
        }
    }
}

fn pack(lsa: &Authority, fixture: &Fixture, password: &[u16]) -> Serialization {
    let mut package = *b"Negotiate\0";
    let label = LSA_STRING {
        Length: (package.len() - 1) as u16,
        MaximumLength: package.len() as u16,
        Buffer: PSTR(package.as_mut_ptr()),
    };
    let mut request = Serialization::default();
    let computer = std::env::var("COMPUTERNAME").unwrap();
    let user = HSTRING::from(format!(
        r"{computer}\{}",
        String::from_utf16(&fixture.0[..fixture.0.len() - 1]).unwrap()
    ));
    let password = PCWSTR(password.as_ptr());
    // SAFETY: all strings are terminated. The system first sizes the
    // serialization, then writes it to the same allocator used by CredUI.
    unsafe {
        LsaLookupAuthenticationPackage(lsa.0, &label, &mut request.package)
            .ok()
            .unwrap();
        let flags = CRED_PACK_PROTECTED_CREDENTIALS;
        let err = CredPackAuthenticationBufferW(flags, &user, password, None, &mut request.size)
            .unwrap_err();
        assert_eq!(err.code(), ERROR_INSUFFICIENT_BUFFER.to_hresult());
        assert_ne!(request.size, 0);
        request.data = CoTaskMemAlloc(request.size as usize);
        assert!(!request.data.is_null());
        request.data.write_bytes(0, request.size as usize);
        let mut written = request.size;
        CredPackAuthenticationBufferW(
            flags,
            &user,
            password,
            Some(request.data.cast()),
            &mut written,
        )
        .unwrap();
        assert_eq!(written, request.size);
    }
    request
}

#[test]
#[ignore = "creates a disposable standard account on a GitHub-hosted Windows runner"]
fn hosted_account_verification() {
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted")
    );
    assert_eq!(
        std::env::var("AGENTENV_TEST_TEMPORARY_WINDOWS_USER").as_deref(),
        Ok("1")
    );
    let mut random = Zeroizing::new([0u8; 24]);
    getrandom::fill(&mut *random).unwrap();
    let encoded = Zeroizing::new(HEXLOWER.encode(&*random));
    let mut password = Zeroizing::new(
        "Ae!7"
            .encode_utf16()
            .chain(encoded.encode_utf16())
            .chain([0])
            .collect::<Vec<_>>(),
    );
    let fixture = Fixture::create(&mut password);
    let lsa = Authority::connect().unwrap();
    let request = pack(&lsa, &fixture, &password);
    let verified = authenticate(&lsa, request).unwrap();
    assert!(fixture.matches(&verified));
    assert_eq!(
        current_user().unwrap().require_same(&verified),
        Err(VaultError::AccountMismatch)
    );
}
