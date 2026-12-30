//! Signs SysPilot's files with an Authenticode certificate, so that Windows
//! names a publisher. This is separate from the release signature the updater
//! checks (`release`).

use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::ptr;

use windows::Win32::Foundation::{
    CERT_E_CHAINING, CERT_E_UNTRUSTEDROOT, HWND, S_OK, TRUST_E_NOSIGNATURE,
};
use windows::Win32::Security::Cryptography::{
    CALG_SHA_256, CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_OPEN_STORE_FLAGS,
    CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W, CERT_STORE_READONLY_FLAG,
    CERT_SYSTEM_STORE_CURRENT_USER, CERT_SYSTEM_STORE_LOCAL_MACHINE, CRYPT_INTEGER_BLOB,
    CertCloseStore, CertFindCertificateInStore, CertFreeCertificateContext, CertOpenStore,
    HCERTSTORE, PKCS_7_ASN_ENCODING, SIGNER_CERT, SIGNER_CERT_0, SIGNER_CERT_POLICY_CHAIN,
    SIGNER_CERT_STORE, SIGNER_CERT_STORE_INFO, SIGNER_CONTEXT, SIGNER_FILE_INFO, SIGNER_NO_ATTR,
    SIGNER_SIGN_FLAGS, SIGNER_SIGNATURE_INFO, SIGNER_SUBJECT_FILE, SIGNER_SUBJECT_INFO,
    SIGNER_SUBJECT_INFO_0, SIGNER_TIMESTAMP_RFC3161, SignerFreeSignerContext, SignerSignEx2,
    X509_ASN_ENCODING, szOID_NIST_sha256,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_IGNORE, WTD_UI_NONE, WinVerifyTrust,
};
use windows::core::{HRESULT, HSTRING, PCSTR, PCWSTR, w};

/// A certificate with its private key.
pub struct Certificate(*const CERT_CONTEXT);

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: the context is owned by this value and not used again.
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}

/// A certificate store, closed on drop.
struct Store(HCERTSTORE);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: the store is open and owned by this value; contexts found
        // in it keep what they need alive.
        let _ = unsafe { CertCloseStore(Some(self.0), 0) };
    }
}

/// The 20 bytes of a SHA-1 thumbprint written as hex.
fn thumbprint_bytes(thumbprint: &str) -> Result<Vec<u8>, String> {
    let wrong =
        || format!("(signing): expected a thumbprint of 40 hex digits | received: {thumbprint}");
    if thumbprint.len() != 40 || !thumbprint.is_ascii() {
        return Err(wrong());
    }
    (0..40)
        .step_by(2)
        .map(|at| u8::from_str_radix(&thumbprint[at..at + 2], 16).map_err(|_| wrong()))
        .collect()
}

impl Certificate {
    /// The certificate with `thumbprint` in the current user's or the
    /// machine's personal store.
    pub fn find(thumbprint: &str) -> Result<Self, String> {
        let mut hash = thumbprint_bytes(thumbprint)?;
        let blob = CRYPT_INTEGER_BLOB { cbData: hash.len() as u32, pbData: hash.as_mut_ptr() };
        let name = w!("MY");
        for location in [CERT_SYSTEM_STORE_CURRENT_USER, CERT_SYSTEM_STORE_LOCAL_MACHINE] {
            let flags = CERT_OPEN_STORE_FLAGS(location)
                | CERT_STORE_OPEN_EXISTING_FLAG
                | CERT_STORE_READONLY_FLAG;
            // SAFETY: this provider takes the store's name as a
            // NUL-terminated wide string.
            let store = unsafe {
                CertOpenStore(
                    CERT_STORE_PROV_SYSTEM_W,
                    Default::default(),
                    None,
                    flags,
                    Some(name.as_ptr().cast()),
                )
            };
            let Ok(store) = store.map(Store) else { continue };
            // SAFETY: the store is open; this kind of search takes a blob,
            // which outlives the call.
            let found = unsafe {
                CertFindCertificateInStore(
                    store.0,
                    X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                    0,
                    CERT_FIND_SHA1_HASH,
                    Some((&raw const blob).cast()),
                    None,
                )
            };
            if !found.is_null() {
                return Ok(Self(found));
            }
        }
        Err(format!(
            "(signing): expected a code-signing certificate with thumbprint {thumbprint} in a personal store | received: none"
        ))
    }
}

/// What Windows makes of the Authenticode signature of `file`.
fn trust(file: &Path) -> HRESULT {
    let path = HSTRING::from(file);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_IGNORE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: every pointer in `data` outlives the call, and the sizes are
    // the structures'.
    HRESULT(unsafe { WinVerifyTrust(HWND::default(), &mut action, (&raw mut data).cast()) })
}

/// Signs `file` with `certificate`, stamped by `timestamp_server` so that the
/// signature outlives the certificate, or not at all when that is `None`.
pub fn sign(
    file: &Path,
    certificate: &Certificate,
    timestamp_server: Option<&str>,
) -> Result<(), String> {
    let path = HSTRING::from(file);
    let mut subject_file = SIGNER_FILE_INFO {
        cbSize: size_of::<SIGNER_FILE_INFO>() as u32,
        pwszFileName: PCWSTR(path.as_ptr()),
        ..Default::default()
    };
    let mut index = 0;
    let subject = SIGNER_SUBJECT_INFO {
        cbSize: size_of::<SIGNER_SUBJECT_INFO>() as u32,
        pdwIndex: &mut index,
        dwSubjectChoice: SIGNER_SUBJECT_FILE,
        Anonymous: SIGNER_SUBJECT_INFO_0 { pSignerFileInfo: &mut subject_file },
    };
    let mut store = SIGNER_CERT_STORE_INFO {
        cbSize: size_of::<SIGNER_CERT_STORE_INFO>() as u32,
        pSigningCert: certificate.0,
        dwCertPolicy: SIGNER_CERT_POLICY_CHAIN,
        ..Default::default()
    };
    let signer = SIGNER_CERT {
        cbSize: size_of::<SIGNER_CERT>() as u32,
        dwCertChoice: SIGNER_CERT_STORE,
        Anonymous: SIGNER_CERT_0 { pCertStoreInfo: &mut store },
        ..Default::default()
    };
    let signature = SIGNER_SIGNATURE_INFO {
        cbSize: size_of::<SIGNER_SIGNATURE_INFO>() as u32,
        algidHash: CALG_SHA_256,
        dwAttrChoice: SIGNER_NO_ATTR,
        ..Default::default()
    };
    let server = timestamp_server.map(HSTRING::from);
    let (stamp, algorithm, server) = match &server {
        Some(server) => {
            (Some(SIGNER_TIMESTAMP_RFC3161), szOID_NIST_sha256, PCWSTR(server.as_ptr()))
        }
        None => (None, PCSTR::null(), PCWSTR::null()),
    };
    let mut context: *mut SIGNER_CONTEXT = ptr::null_mut();
    // SAFETY: every structure and what it points to outlives the call, and
    // each size is its structure's; `context` is a valid out-pointer.
    let signed = unsafe {
        SignerSignEx2(
            SIGNER_SIGN_FLAGS::default(),
            &subject,
            &signer,
            &signature,
            None,
            stamp,
            algorithm,
            server,
            None,
            None,
            &mut context,
            None,
            None::<*const c_void>,
        )
    };
    if !context.is_null() {
        // SAFETY: the call above allocated it, and nothing else uses it.
        let _ = unsafe { SignerFreeSignerContext(context) };
    }
    let failed = |received: String| {
        format!("(signing): expected {} to be signed | received: {received}", file.display())
    };
    signed.map_err(|error| failed(error.to_string()))?;
    // A certificate nobody trusts yet still signs; anything else failed.
    match trust(file) {
        S_OK => println!("{}: signed", file.display()),
        CERT_E_UNTRUSTEDROOT | CERT_E_CHAINING => {
            println!("{}: signed, by a certificate this PC doesn't trust", file.display());
        }
        TRUST_E_NOSIGNATURE => return Err(failed("no signature".to_owned())),
        other => return Err(failed(other.message())),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchDir;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::Security::Cryptography::{
        BCRYPT_RSA_ALGORITHM, CERT_KEY_SPEC, CERT_X500_NAME_STR, CRYPT_ALGORITHM_IDENTIFIER,
        CertCreateSelfSignCertificate, CertStrToNameW, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE,
        MS_KEY_STORAGE_PROVIDER, NCRYPT_FLAGS, NCRYPT_HANDLE, NCRYPT_KEY_HANDLE,
        NCRYPT_OVERWRITE_KEY_FLAG, NCRYPT_PROV_HANDLE, NCryptCreatePersistedKey, NCryptDeleteKey,
        NCryptFinalizeKey, NCryptFreeObject, NCryptOpenStorageProvider, szOID_RSA_SHA256RSA,
    };
    use windows::core::PSTR;

    /// A self-signed certificate in no store. The signing functions look its
    /// key up by name, so that is in the user's key folder until this is
    /// dropped.
    struct ThrowawayCertificate {
        certificate: Certificate,
        key: NCRYPT_KEY_HANDLE,
    }

    impl Drop for ThrowawayCertificate {
        fn drop(&mut self) {
            // SAFETY: the key is open; this also frees its handle.
            let _ = unsafe { NCryptDeleteKey(self.key, 0) };
        }
    }

    fn throwaway_certificate() -> ThrowawayCertificate {
        // Two tests can run in one process.
        static CREATED: AtomicU32 = AtomicU32::new(0);
        let count = CREATED.fetch_add(1, Ordering::Relaxed);
        let key_name = format!("SysPilot-Test-{}-{count}", std::process::id());
        let mut provider = NCRYPT_PROV_HANDLE::default();
        // SAFETY: `provider` is a valid out-pointer.
        unsafe { NCryptOpenStorageProvider(&mut provider, MS_KEY_STORAGE_PROVIDER, 0) }.unwrap();
        let mut key = NCRYPT_KEY_HANDLE::default();
        // SAFETY: the provider is open and the name outlives the call. One a
        // killed run left under the same name is replaced.
        unsafe {
            NCryptCreatePersistedKey(
                provider,
                &mut key,
                BCRYPT_RSA_ALGORITHM,
                &HSTRING::from(key_name),
                CERT_KEY_SPEC(0),
                NCRYPT_OVERWRITE_KEY_FLAG,
            )
        }
        .unwrap();
        // SAFETY: the key was just created.
        unsafe { NCryptFinalizeKey(key, NCRYPT_FLAGS(0)) }.unwrap();
        // SAFETY: the provider is open and not used again; the key keeps it.
        unsafe { NCryptFreeObject(NCRYPT_HANDLE(provider.0)) }.unwrap();

        let mut name = [0u8; 256];
        let mut length = name.len() as u32;
        // SAFETY: `name` is writable for `length` bytes.
        unsafe {
            CertStrToNameW(
                X509_ASN_ENCODING,
                w!("CN=SysPilot-Test"),
                CERT_X500_NAME_STR,
                None,
                Some(name.as_mut_ptr()),
                &mut length,
                None,
            )
        }
        .unwrap();
        let subject = CRYPT_INTEGER_BLOB { cbData: length, pbData: name.as_mut_ptr() };
        let algorithm = CRYPT_ALGORITHM_IDENTIFIER {
            pszObjId: PSTR(szOID_RSA_SHA256RSA.0.cast_mut()),
            ..Default::default()
        };
        // SAFETY: the key is alive, and the subject and algorithm outlive
        // the call.
        let context = unsafe {
            CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(key.0)),
                &subject,
                Default::default(),
                None,
                Some(&algorithm),
                None,
                None,
                None,
            )
        };
        assert!(!context.is_null(), "{}", windows::core::Error::from_thread());
        ThrowawayCertificate { certificate: Certificate(context), key }
    }

    #[test]
    fn a_file_is_signed_and_a_change_breaks_the_signature() {
        let scratch = ScratchDir::create("authenticode-test").unwrap();
        let file = scratch.path().join("program [1].exe");
        fs::copy(std::env::current_exe().unwrap(), &file).unwrap();
        assert_eq!(trust(&file), TRUST_E_NOSIGNATURE);
        sign(&file, &throwaway_certificate().certificate, None).unwrap();
        assert_eq!(trust(&file), CERT_E_UNTRUSTEDROOT);

        let mut bytes = fs::read(&file).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::write(&file, bytes).unwrap();
        assert_ne!(trust(&file), CERT_E_UNTRUSTEDROOT);
    }

    #[test]
    fn a_file_that_cannot_be_signed_is_named() {
        let scratch = ScratchDir::create("authenticode-test").unwrap();
        let file = scratch.path().join("text.exe");
        fs::write(&file, "plain text").unwrap();
        let message = sign(&file, &throwaway_certificate().certificate, None).unwrap_err();
        let expected = format!("(signing): expected {} to be signed | received: ", file.display());
        assert!(message.starts_with(&expected), "{message}");
    }

    #[test]
    fn certificates_are_looked_up_by_thumbprint() {
        let unknown = "00112233445566778899AABBCCDDEEFF00112233";
        assert_eq!(
            Certificate::find(unknown).err().unwrap(),
            format!(
                "(signing): expected a code-signing certificate with thumbprint {unknown} in a personal store | received: none"
            )
        );
        for wrong in ["", "0011", "zz112233445566778899AABBCCDDEEFF00112233"] {
            assert_eq!(
                Certificate::find(wrong).err().unwrap(),
                format!("(signing): expected a thumbprint of 40 hex digits | received: {wrong}")
            );
        }
    }
}
