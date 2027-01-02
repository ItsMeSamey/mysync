//! Current SDK facade uses the same pure canonical codec as app owners.
pub use mysync_operation_codec::owned_body_local::*;
#[cfg(test)]
mod tests{
#[test]fn exact_android_mode12_confirmation_preserves_original_mode_fence(){
 let account="1".repeat(64);let epoch="2".repeat(64);let mut exact=Vec::new();crate::resource_exchange::write_android_confirmation(&mut exact,crate::resource_exchange::APP_OWNED_OPERATIONS,Some((&account,&epoch))).unwrap();assert_eq!(crate::resource_exchange::read_android_confirmation_mode_checked(&mut exact.as_slice(),&[crate::resource_exchange::APP_OWNED_OPERATIONS],&account,&epoch,|_|Ok(())),Ok(crate::resource_exchange::APP_OWNED_OPERATIONS));assert!(crate::resource_exchange::read_android_confirmation_mode_checked(&mut exact.as_slice(),&[crate::resource_exchange::MAIL_OWNER],&account,&epoch,|_|Ok(())).is_err());
}
}
