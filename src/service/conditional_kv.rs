//! Conditional settings writes share the existing resource lifecycle and state admission locks.
use super::*;
use centeral_sdk::conditional_kv::{
    KvMutation, KvMutationOutcome, KvMutationRejection, KvMutationTarget,
};

fn response(outcome: KvMutationOutcome) -> Response {
    Response::KvMutation(outcome)
}
fn denied(reason: KvMutationRejection) -> Response {
    response(KvMutationOutcome::Rejected { reason })
}

#[cfg(test)]
#[derive(Default)]
struct AdmissionHook {
    entered: Notify,
    resume: Notify,
}

enum ConditionalAppendPlan {
    Reserved(crate::backend::PreparedCompletionAppend),
    Deferred(Vec<u8>),
}

impl CenteralService {
    fn check_conditional_kv(
        &self,
        state: &ServiceState,
        app: &str,
        expected: &KvMutationTarget,
    ) -> Result<(), KvMutationRejection> {
        if local_integration::own_data::check(self, state, app).is_err() {
            return Err(KvMutationRejection::PermissionDenied);
        }
        if self
            .app_registration_binding(state, app)
            .ok()
            .flatten()
            .as_ref()
            != Some(&expected.registration)
        {
            return Err(KvMutationRejection::BindingChanged);
        }
        if state
            .pending_resource_deletions
            .contains(&expected.resource.key)
            || state
                .resources
                .iter()
                .find(|resource| resource.key == expected.resource.key)
                != Some(&expected.resource)
        {
            return Err(KvMutationRejection::ResourceChanged);
        }
        Ok(())
    }

    pub(super) async fn conditional_kv_read(
        &self,
        app: &str,
        expected: KvMutationTarget,
        key: String,
        offset: u64,
        length: u32,
        expected_hash: Option<String>,
    ) -> Response {
        self.conditional_kv_read_inner(app, expected, key, offset, length, expected_hash, false, || true).await
    }

    pub(super) async fn conditional_kv_read_full(
        &self,
        app: &str,
        expected: KvMutationTarget,
        key: String,
    ) -> Response {
        self.conditional_kv_read_inner(app, expected, key, 0, 0, None, true, || true).await
    }
    pub(super) async fn conditional_kv_read_full_owned(&self, app:&str, expected:KvMutationTarget, key:String, live:impl FnMut()->bool)->Response{
        self.conditional_kv_read_inner(app,expected,key,0,0,None,true,live).await
    }

    pub(super) async fn conditional_kv_read_range_owned(&self,app:&str,expected:KvMutationTarget,key:String,
        offset:u64,length:u32,expected_hash:Option<String>,live:impl FnMut()->bool)->Response{
        self.conditional_kv_read_inner(app,expected,key,offset,length,expected_hash,false,live).await
    }

    async fn conditional_kv_read_inner(
        &self,
        app: &str,
        expected: KvMutationTarget,
        key: String,
        offset: u64,
        length: u32,
        expected_hash: Option<String>,
        full: bool,
        mut live: impl FnMut() -> bool,
    ) -> Response {
        if expected.validate_for(app).is_err()
            || key.is_empty()
            || key.len() > MAX_KV_KEY_BYTES
            || length > centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES
            || offset.checked_add(u64::from(length)).is_none()
            || expected_hash.as_ref().is_some_and(|hash| {
                hash.len() != 64
                    || !hash
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        {
            return rejected("conditional_target", "invalid exact-target snapshot range");
        }
        let lifecycle = self
            .resource_lifecycle_lock(&storage_id(&expected.resource.key))
            .lock_owned()
            .await;
        let state = self.state.clone().lock_owned().await;
        if self.check_conditional_kv(&state, app, &expected).is_err() {
            return rejected("conditional_target", "original settings target changed");
        }
        if let Err(response) = Self::owned_resource_locked(
            &state,
            app,
            &expected.resource.key.resource_id,
            &[ResourceKind::KeyValue],
        ) {
            return *response;
        }
        // Actual original OS identity is sampled on the retained JNI thread
        // after all awaits and before the real backend materialization.
        if !live() { return rejected("conditional_target", "original application owner changed"); }
        #[cfg(feature = "gallery-owner-review")]
        let gallery = if app == gallery_owner::NAMESPACE {
            let Some(binding) = self.gallery_binding(&state, &expected.resource).filter(|_| full) else {
                return rejected("conditional_target", "Gallery binding unavailable");
            };
            Some(binding.clone())
        } else { None };
        let ownership: crate::backend::CompletionOwnership =
            Arc::new(std::sync::Mutex::new(Box::new((state, lifecycle))));
        let backends = self.backends.with_completion_ownership(ownership);
        // This clone and every queued read own the same guards. Cancellation cannot
        // make already queued storage work open a replacement path.
        if !full {
            // The common projected reader retains the exact completion
            // owner and lifecycle. A zero-length hash check does not build
            // another full ciphertext Vec; legacy row grammar retains its
            // existing exact decoder fallback.
            return match self.materialize_kv_range_with_backend(&expected.resource,&key,offset,length,true,&backends).await {
                Ok(Some(page))=>{
                    let Some(digest)=page.digest else{return rejected("storage","conditional snapshot hash unavailable");};
                    let content_hash=hex::encode(digest);
                    if expected_hash.as_ref().is_some_and(|hash|hash!=&content_hash){
                        return rejected("snapshot_changed","value changed during snapshot read");
                    }
                    if offset>page.total_size{return rejected("range","value range starts past the end of the value");}
                    Response::ValueRange(centeral_sdk::ValueRange{value:Some(page.bytes),content_hash:Some(content_hash),total_size:page.total_size})
                },
                Ok(None) if expected_hash.is_some()=>rejected("snapshot_changed","value disappeared during snapshot read"),
                Ok(None)=>Response::ValueRange(centeral_sdk::ValueRange{value:None,content_hash:None,total_size:0}),
                Err(error)=>rejected("storage",&error),
            };
        }
        let read = || self.materialize_kv_resource_with_backend(&expected.resource,&key,&backends);
        #[cfg(feature = "gallery-owner-review")]
        let result = match gallery {
            Some(binding) => self.gallery_read(&binding,&expected.resource,&key,&backends).await,
            None => read().await,
        };
        #[cfg(not(feature = "gallery-owner-review"))]
        let result = read().await;
        match result {
            Ok(Some(value))=>{
                if value.len()>centeral_sdk::conditional_kv::MAX_VALUE_BYTES{
                    return rejected("range","full conditional snapshot exceeds value bound");
                }
                let content_hash=hex::encode(Sha256::digest(&value));
                let total_size=value.len() as u64;
                Response::ValueRange(centeral_sdk::ValueRange{value:Some(value),content_hash:Some(content_hash),total_size})
            },
            Ok(None)=>Response::ValueRange(centeral_sdk::ValueRange{value:None,content_hash:None,total_size:0}),
            Err(error)=>rejected("storage",&error),
        }
    }

    // Shared exact revision allocation, encoding, bounds and rollback.
    // The retained FD lease needs a nonblocking queue reservation before
    // persistence so its final admission is synchronous. Ordinary callers
    // retain the existing deferred queue behavior.
    fn prepare_conditional_kv(&self,state:&mut ServiceState,resource:&ResourceRecord,storage:&str,
        mutation:KvMutation,reserve:bool)->Result<(ConditionalAppendPlan,Vec<u8>,String),String>{
        let previous_kv=state.kv_revision_sequences.get(storage).copied();
        let previous_mutation=state.resource_mutation_sequences.get(storage).copied();
        let (key,value)=match mutation{
            KvMutation::Put{key,value}=>(key,Some(value)),
            KvMutation::Delete{key}=>(key,None),
        };
        let mut debt_rollback=None;
        let prepared=(||{
            #[cfg(feature = "gallery-owner-review")]
            let value = if resource.key.app_id == gallery_owner::NAMESPACE {
                // State remains locked through allocation of this exact next revision.
                let counter = previous_kv.unwrap_or(state.next_mutation_sequence)
                    .checked_add(1).ok_or("Gallery revision exhausted")?;
                Some(self.gallery_seal(state,resource,&key,value.as_deref().ok_or("Gallery delete refused")?,counter)
                    .ok_or("Gallery signing unavailable")?)
            } else { value };
            let block=encode_kv_operation_locked(state,&resource.key,key,value)?;
            if block.len()>MAX_RESOURCE_MUTATION_BYTES{return Err("conditional mutation exceeds replicated bound".into());}
            let mutation_id=allocate_resource_mutation_id(state,&resource.key)?;
            let stored=encode_core_entry(&mutation_id,&block)?;
            let plan=if reserve{
                ConditionalAppendPlan::Reserved(self.backends.try_prepare_completion_append(self.resource_path(&resource.key),stored)?)
            }else{ConditionalAppendPlan::Deferred(stored)};
            debt_rollback=self.prepare_local_pending_debt_locked(state,resource,&mutation_id,None);
            self.persist(state)?;
            Ok::<_,String>((plan,block,mutation_id))
        })();
        if prepared.is_err(){
            if let Some(previous)=debt_rollback{state.resource_recovery_debt=previous;}
            match previous_kv{
                Some(value)=>{state.kv_revision_sequences.insert(storage.into(),value);}
                None=>{state.kv_revision_sequences.remove(storage);}
            }
            match previous_mutation{
                Some(value)=>{state.resource_mutation_sequences.insert(storage.into(),value);}
                None=>{state.resource_mutation_sequences.remove(storage);}
            }
        }
        prepared
    }

    pub(super) async fn conditional_kv_mutation(
        &self,
        app: &str,
        expected: KvMutationTarget,
        mutation: KvMutation,
    ) -> Response {
        self.conditional_kv_inner(
            app,
            expected,
            mutation,
            false,
            || true,
            #[cfg(test)]
            None,
        )
        .await
    }
    pub(super) async fn conditional_kv_mutation_owned(&self,app:&str,expected:KvMutationTarget,mutation:KvMutation,live:impl FnMut()->bool)->Response{
        self.conditional_kv_inner(app,expected,mutation,false,live,#[cfg(test)] None).await
    }

    /// First historical credential seed is not a normal overwrite. Only the
    /// actual typed owner can test the original resource's completely empty
    /// history under the very same lifecycle and State commit ownership.
    #[cfg(any(all(target_os="linux",feature="desktop-native-mail"),feature="android-native-specialized"))]
    pub(super) async fn conditional_kv_seed_empty_owned(&self,app:&str,expected:KvMutationTarget,
        mutation:KvMutation,live:impl FnMut()->bool)->Response{
        if self.local_own_data_owner.is_none()||app!="app.smallthingz.bettermail"
            ||expected.resource.key.resource_id!="account-only-v1:bettermail-credentials"
            ||!matches!(&mutation,KvMutation::Put{..}){
            return denied(KvMutationRejection::PermissionDenied);
        }
        self.conditional_kv_inner(app,expected,mutation,true,live,#[cfg(test)] None).await
    }

    async fn conditional_kv_inner(
        &self,
        app: &str,
        expected: KvMutationTarget,
        mutation: KvMutation,
        require_empty_history:bool,
        mut live: impl FnMut() -> bool,
        #[cfg(test)] hook: Option<&AdmissionHook>,
    ) -> Response {
        if expected.validate_for(app).is_err() || mutation.validate().is_err() {
            return denied(KvMutationRejection::Invalid);
        }
        let resource = &expected.resource;
        let storage = storage_id(&resource.key);
        let lifecycle = Arc::new(self.resource_lifecycle_lock(&storage).lock_owned().await);
        {
            let state = self.state.lock().await;
            // Avoid opening a backend for an already absent/replaced resource.
            if let Err(reason) = self.check_conditional_kv(&state, app, &expected) {
                return denied(reason);
            }
            if Self::ensure_resource_write_locked(&state, resource).is_err() {
                return denied(KvMutationRejection::PermissionDenied);
            }
        }
        // Index preparation takes State internally. It must precede final admission.
        if self
            .ensure_core_mutation_index(resource, false)
            .await
            .is_err()
        {
            return denied(KvMutationRejection::StorageUnavailable);
        }
        let mut state = self.state.clone().lock_owned().await;
        // This is the admission comparison, repeated after every preparatory await.
        // Retain State across the append: account, registration, resource metadata
        // and current write rights cannot change between this check and storage.
        if let Err(reason) = self.check_conditional_kv(&state, app, &expected) {
            return denied(reason);
        }
        if Self::ensure_resource_write_locked(&state, resource).is_err() {
            return denied(KvMutationRejection::PermissionDenied);
        }
        #[cfg(feature = "gallery-owner-review")]
        if app == gallery_owner::NAMESPACE {
            let KvMutation::Put { key, value } = &mutation else { return denied(KvMutationRejection::PermissionDenied) };
            if !live() { return denied(KvMutationRejection::PermissionDenied); }
            match self.gallery_prepare(&state, resource, key, value).await {
                Some(true) => (),
                Some(false) => {
                    if !live() || local_integration::own_data::admit(self,&state,app).is_err() {
                        return denied(KvMutationRejection::PermissionDenied);
                    }
                    // Only the own-data client receives Applied. No append or wake.
                    return response(KvMutationOutcome::Applied { mutation_id: String::new() });
                }
                None => return denied(KvMutationRejection::PermissionDenied),
            }
        }
        if require_empty_history{
            // The actual resource lifecycle lock excludes all local and
            // replicated append admission, and State pins the same owner and
            // resource. One actual block read proves local empty history;
            // any entry, including a tombstone or old removed writer, refuses
            // seeding without rescanning each device or decoding credentials.
            if !live(){return denied(KvMutationRejection::PermissionDenied);}
            match self.backends.blocks(self.resource_path(&resource.key),0,1).await{
                Ok(blocks) if blocks.is_empty()=>{},
                Ok(_)=>return denied(KvMutationRejection::PermissionDenied),
                Err(_)=>return denied(KvMutationRejection::StorageUnavailable),
            }
        }
        if self.local_own_data_owner.is_some() {
            // Complete every await before capturing the original admission.
            // The synchronous reservation, persisted clocks and queue commit
            // belong to that exact lease; cancellation cannot replay it.
            let mut core_indexes = self.core_mutation_indexes.lock().await;
            let mut kv_indexes = self.kv_read_indexes.lock().await;
            let pending = {
                // Same JNI worker, exact OS package/install epoch recheck.
                // No async wait before acquiring the original native lease
                // and committing the already bounded append.
                if !live() { return denied(KvMutationRejection::PermissionDenied); }
                let guard = match local_integration::own_data::admit(self, &state, app) {
                    Ok(guard) => guard,
                    Err(_) => return denied(KvMutationRejection::PermissionDenied),
                };
                let (plan, block, mutation_id) = match self.prepare_conditional_kv(&mut state, resource, &storage, mutation, true) {
                    Ok(value) => value,
                    Err(_) => return denied(KvMutationRejection::StorageUnavailable),
                };
                let ConditionalAppendPlan::Reserved(prepared) = plan else { unreachable!() };
                core_indexes.remove(&storage);
                kv_indexes.remove(&storage);
                let ownership: crate::backend::CompletionOwnership =
                    Arc::new(std::sync::Mutex::new(Box::new((state, lifecycle.clone()))));
                let pending = prepared.commit(ownership);
                drop(guard);
                (pending, block, mutation_id)
            };
            drop(core_indexes);
            drop(kv_indexes);
            let (pending, block, mutation_id) = pending;
            if pending.wait().await.is_err() { return response(KvMutationOutcome::Unknown); }
            self.broadcast_resource_mutation(resource.clone(), mutation_id.clone(), ResourceMutation::CoreBlock { block }).await;
            return response(KvMutationOutcome::Applied { mutation_id });
        }
        let (plan, block, mutation_id) = match self.prepare_conditional_kv(&mut state, resource, &storage, mutation, false) {
            Ok(value) => value,
            Err(_) => return denied(KvMutationRejection::StorageUnavailable),
        };
        let ConditionalAppendPlan::Deferred(stored) = plan else { unreachable!() };
        #[cfg(test)]
        if let Some(hook) = hook {
            hook.entered.notify_one();
            hook.resume.notified().await;
        }
        // Invalidate before queue commitment, including the abandoned-handler path.
        // Subsequent reads rebuild from actual storage; no caller must finish bookkeeping.
        self.core_mutation_indexes.lock().await.remove(&storage);
        self.kv_read_indexes.lock().await.remove(&storage);
        // State moves into the command; lifecycle has a second owner retained here
        // through best-effort replication. Cancellation drops this clone only.
        let ownership: crate::backend::CompletionOwnership =
            Arc::new(std::sync::Mutex::new(Box::new((state, lifecycle.clone()))));
        let backends = self.backends.with_completion_ownership(ownership);
        let appended = backends
            .append(self.resource_path(&resource.key), stored)
            .await;
        drop(backends);
        if appended.is_err() {
            // Backend errors can follow partial/complete storage work. Never call
            // this rejection or roll back a clock whose append may be durable.
            return response(KvMutationOutcome::Unknown);
        }
        self.broadcast_resource_mutation(
            resource.clone(),
            mutation_id.clone(),
            ResourceMutation::CoreBlock { block },
        )
        .await;
        response(KvMutationOutcome::Applied { mutation_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
    use futures::FutureExt;
    use std::panic::AssertUnwindSafe;
    const APP: &str = "conditional.settings";

    async fn fixture(service: &CenteralService) -> KvMutationTarget {
        service.set_local_public_key("a".repeat(64)).await.unwrap();
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Settings".into(),
                        protocols: Vec::new(),
                    })
                )
                .await,
            Response::App(_)
        ));
        let Response::Resource(resource) = service
            .handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: "settings".into(),
                    display_name: "Settings".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                }),
            )
            .await
        else {
            panic!("resource registration");
        };
        let registration = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, APP)
                .unwrap()
                .unwrap()
        };
        KvMutationTarget {
            registration,
            resource,
        }
    }
    fn put(value: &[u8]) -> KvMutation {
        KvMutation::Put {
            key: "theme".into(),
            value: value.to_vec(),
        }
    }
    async fn get(service: &CenteralService) -> Response {
        service
            .handle(
                APP,
                Request::KvGet {
                    resource_id: "settings".into(),
                    key: "theme".into(),
                },
            )
            .await
    }
    async fn finish(service: &CenteralService, checked: std::thread::Result<()>) {
        service.backends.shutdown().await.unwrap();
        if let Err(error) = checked {
            std::panic::resume_unwind(error);
        }
    }

    #[tokio::test]
    async fn conditional_kv_rejects_replacement_after_wait_and_full_snapshot_drift() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            assert!(matches!(
                service
                    .conditional_kv_mutation(APP, expected.clone(), put(b"old"))
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            let storage = storage_id(&expected.resource.key);
            let lifecycle = service.resource_lifecycle_lock(&storage).lock_owned().await;
            // Model the committed logical removal under the exact existing State lock,
            // then use the real lifecycle deletion and registration backend paths.
            {
                let mut state = service.state.lock().await;
                state
                    .resources
                    .retain(|resource| resource.key != expected.resource.key);
                state
                    .pending_resource_deletions
                    .push(expected.resource.key.clone());
                service.persist(&state).unwrap();
            }
            service
                .finish_resource_deletion_locked(&expected.resource.key)
                .await
                .unwrap();
            let replacing = service.handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: "settings".into(),
                    display_name: "Settings".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                }),
            );
            tokio::pin!(replacing);
            assert!(futures::poll!(replacing.as_mut()).is_pending());
            let pending =
                service.conditional_kv_mutation(APP, expected.clone(), put(b"must-not-land"));
            tokio::pin!(pending);
            assert!(
                futures::poll!(pending.as_mut()).is_pending(),
                "old snapshot waits behind the real replacement lifecycle owner"
            );
            drop(lifecycle);
            let (replacement, rejected) = tokio::join!(replacing, pending);
            let Response::Resource(replacement) = replacement else {
                panic!("replacement resource");
            };
            assert_ne!(replacement.public_key, expected.resource.public_key);
            assert_eq!(rejected, denied(KvMutationRejection::ResourceChanged));
            assert_eq!(get(&service).await, Response::Value(None));
            let current = KvMutationTarget {
                registration: expected.registration.clone(),
                resource: replacement,
            };
            for mismatch in 0..6 {
                let mut stale = current.clone();
                match mismatch {
                    0 => stale.registration.provider_instance = "d".repeat(32),
                    1 => stale.registration.account_public_key = "e".repeat(64),
                    2 => stale.registration.registration_revision.push_str("-old"),
                    3 => stale.registration.app.display_name.push_str(" old"),
                    4 => stale.resource.display_name.push_str(" old"),
                    _ => {
                        stale
                            .resource
                            .metadata
                            .insert("purpose".into(), "old".into());
                    }
                }
                let reason = if mismatch < 4 {
                    KvMutationRejection::BindingChanged
                } else {
                    KvMutationRejection::ResourceChanged
                };
                assert_eq!(
                    service
                        .conditional_kv_mutation(APP, stale, put(b"forbidden"))
                        .await,
                    denied(reason)
                );
                assert_eq!(get(&service).await, Response::Value(None));
            }
            assert!(matches!(
                service
                    .conditional_kv_mutation(APP, current.clone(), put(b"new"))
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            assert_eq!(get(&service).await, Response::Value(Some(b"new".to_vec())));
            assert_eq!(
                service
                    .conditional_kv_mutation(
                        APP,
                        expected,
                        KvMutation::Delete {
                            key: "theme".into()
                        }
                    )
                    .await,
                denied(KvMutationRejection::ResourceChanged)
            );
            assert_eq!(get(&service).await, Response::Value(Some(b"new".to_vec())));
            assert!(matches!(
                service
                    .conditional_kv_mutation(
                        APP,
                        current,
                        KvMutation::Delete {
                            key: "theme".into()
                        }
                    )
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            assert_eq!(get(&service).await, Response::Value(None));
        })
        .catch_unwind()
        .await;
        finish(&service, checked).await;
    }

    #[tokio::test]
    async fn conditional_kv_holds_state_and_lifecycle_until_original_append_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            let hook = AdmissionHook::default();
            let mutation = service.conditional_kv_inner(APP, expected.clone(), put(b"admitted"), false, || true, Some(&hook));
            tokio::pin!(mutation);
            tokio::select! { biased; result = mutation.as_mut() => panic!("append unexpectedly completed: {result:?}"), _ = hook.entered.notified() => {} }
            assert!(service.state.try_lock().is_err(), "account/registration/permission/resource changes remain excluded");
            let lifecycle = service.resource_lifecycle_lock(&storage_id(&expected.resource.key));
            assert!(lifecycle.try_lock().is_err(), "physical deletion/recreation remains excluded");
            let replacement = service.handle(APP, Request::RegisterApp(AppRegistration { display_name: "Changed name".into(), protocols: Vec::new() }));
            tokio::pin!(replacement);
            assert!(futures::poll!(replacement.as_mut()).is_pending(), "real registration replacement cannot cross admission");
            hook.resume.notify_one();
            let (applied, replaced) = tokio::join!(mutation, replacement);
            assert!(matches!(applied, Response::KvMutation(KvMutationOutcome::Applied { .. })));
            assert!(matches!(replaced, Response::App(_)));
            assert_eq!(get(&service).await, Response::Value(Some(b"admitted".to_vec())));
            assert_eq!(service.conditional_kv_mutation(APP, expected, put(b"stale")).await, denied(KvMutationRejection::BindingChanged));
            assert_eq!(get(&service).await, Response::Value(Some(b"admitted".to_vec())));
        }).catch_unwind().await;
        finish(&service, checked).await;
    }

    #[tokio::test]
    async fn conditional_kv_append_error_is_unknown_and_permission_is_current() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            // An unshared locally-owned resource is writable; unknown ownership is not.
            {
                let mut state = service.state.lock().await;
                state
                    .resource_owners
                    .insert(resource_entity_id(&expected.resource.key), "f".repeat(64));
            }
            assert_eq!(
                service
                    .conditional_kv_mutation(APP, expected.clone(), put(b"denied"))
                    .await,
                denied(KvMutationRejection::PermissionDenied)
            );
            {
                let mut state = service.state.lock().await;
                state.resource_owners.insert(
                    resource_entity_id(&expected.resource.key),
                    expected.registration.account_public_key.clone(),
                );
            }
            assert!(matches!(
                service
                    .conditional_kv_mutation(APP, expected.clone(), put(b"retained"))
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            service
                .ensure_core_mutation_index(&expected.resource, false)
                .await
                .unwrap();
            service.backends.shutdown().await.unwrap();
            // The index is already complete. Admission succeeds and the append call
            // fails; no result may translate that ambiguous storage phase to rejection.
            assert_eq!(
                service
                    .conditional_kv_mutation(APP, expected, put(b"uncertain"))
                    .await,
                response(KvMutationOutcome::Unknown)
            );
        })
        .catch_unwind()
        .await;
        finish(&service, checked).await;
    }
    #[tokio::test]
    async fn conditional_kv_abandoned_queued_append_keeps_original_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            // Populate the existing index before pausing the real storage actor.
            service
                .ensure_core_mutation_index(&expected.resource, false)
                .await
                .unwrap();
            let resume = service.backends.pause_for_conditional_kv_test().await;
            let mut operation = Box::pin(service.conditional_kv_mutation(
                APP,
                expected.clone(),
                put(b"original-queued"),
            ));
            assert!(futures::poll!(operation.as_mut()).is_pending());
            assert_eq!(
                service.backends.queued_for_conditional_kv_test(),
                1,
                "exact append accepted behind paused storage"
            );
            // Models SDK connection task abortion on normal Server shutdown.
            drop(operation);
            assert!(
                service.state.try_lock().is_err(),
                "queued append owns account/registration guards after handler loss"
            );
            let lifecycle = service.resource_lifecycle_lock(&storage_id(&expected.resource.key));
            assert!(
                lifecycle.try_lock().is_err(),
                "queued append still owns exact resource generation"
            );
            let switching = service.set_local_public_key("b".repeat(64));
            tokio::pin!(switching);
            assert!(
                futures::poll!(switching.as_mut()).is_pending(),
                "normal account change waits for the accepted original append"
            );
            let replacing = service.handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: "settings".into(),
                    display_name: "New metadata".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                }),
            );
            tokio::pin!(replacing);
            assert!(
                futures::poll!(replacing.as_mut()).is_pending(),
                "resource lifecycle mutation also waits"
            );
            assert!(
                !service
                    .core_mutation_indexes
                    .lock()
                    .await
                    .contains_key(&storage_id(&expected.resource.key)),
                "canceled handler leaves no falsely complete index"
            );
            resume.send(()).unwrap();
            let (switched, replaced) = tokio::join!(switching, replacing);
            switched.unwrap();
            let Response::Resource(replaced) = replaced else {
                panic!("same-resource registration");
            };
            assert_eq!(
                replaced.public_key, expected.resource.public_key,
                "existing registration reuses the original storage"
            );
            service
                .set_local_public_key(expected.registration.account_public_key.clone())
                .await
                .unwrap();
            assert_eq!(
                get(&service).await,
                Response::Value(Some(b"original-queued".to_vec()))
            );
            // Physical retirement and same-key recreation follow the accepted append.
            let guard = lifecycle.lock_owned().await;
            {
                let mut state = service.state.lock().await;
                state
                    .resources
                    .retain(|row| row.key != expected.resource.key);
                state
                    .pending_resource_deletions
                    .push(expected.resource.key.clone());
                service.persist(&state).unwrap();
            }
            service
                .finish_resource_deletion_locked(&expected.resource.key)
                .await
                .unwrap();
            drop(guard);
            let Response::Resource(new_resource) = service
                .handle(
                    APP,
                    Request::RegisterResource(ResourceRegistration {
                        id: "settings".into(),
                        display_name: "New resource".into(),
                        kind: ResourceKind::KeyValue,
                        metadata: BTreeMap::new(),
                    }),
                )
                .await
            else {
                panic!("new resource");
            };
            assert_ne!(new_resource.public_key, expected.resource.public_key);
            assert_eq!(
                get(&service).await,
                Response::Value(None),
                "accepted original ID/bytes never retarget recreated storage"
            );
            let current = KvMutationTarget {
                resource: new_resource,
                ..expected.clone()
            };
            service
                .ensure_core_mutation_index(&current.resource, false)
                .await
                .unwrap();
            let resume = service.backends.pause_for_conditional_kv_test().await;
            let mut operation =
                Box::pin(service.conditional_kv_mutation(APP, current, put(b"shutdown-drained")));
            assert!(futures::poll!(operation.as_mut()).is_pending());
            assert_eq!(service.backends.queued_for_conditional_kv_test(), 1);
            drop(operation);
            let shutdown = service.backends.shutdown();
            tokio::pin!(shutdown);
            assert!(
                futures::poll!(shutdown.as_mut()).is_pending(),
                "normal shutdown waits for accepted original work"
            );
            assert!(service.state.try_lock().is_err());
            resume.send(()).unwrap();
            shutdown.await.unwrap();
            assert!(service.state.try_lock().is_ok());
            let reopened = CenteralService::open(directory.path().to_path_buf()).unwrap();
            let value = get(&reopened).await;
            reopened.backends.shutdown().await.unwrap();
            assert_eq!(
                value,
                Response::Value(Some(b"shutdown-drained".to_vec())),
                "normal shutdown retained accepted original append despite lost caller"
            );
        })
        .catch_unwind()
        .await;
        finish(&service, checked).await;
    }

    #[tokio::test]
    async fn conditional_kv_read_binds_actual_storage_and_rejects_restored_snapshot_trick() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            assert!(matches!(
                service
                    .conditional_kv_mutation(APP, expected.clone(), put(b"original"))
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            let resume = service.backends.pause_for_conditional_kv_test().await;
            let mut reading = Box::pin(service.conditional_kv_read(
                APP,
                expected.clone(),
                "theme".into(),
                0,
                32768,
                None,
            ));
            assert!(futures::poll!(reading.as_mut()).is_pending());
            assert_eq!(service.backends.queued_for_conditional_kv_test(), 1);
            assert!(
                service.state.try_lock().is_err(),
                "target cannot be replaced/restored during actual read"
            );
            let lifecycle = service.resource_lifecycle_lock(&storage_id(&expected.resource.key));
            assert!(lifecycle.try_lock().is_err());
            resume.send(()).unwrap();
            let Response::ValueRange(value) = reading.await else {
                panic!("original read");
            };
            assert_eq!(value.value, Some(b"original".to_vec()));
            let guard = lifecycle.lock_owned().await;
            {
                let mut state = service.state.lock().await;
                state
                    .resources
                    .retain(|row| row.key != expected.resource.key);
                state
                    .pending_resource_deletions
                    .push(expected.resource.key.clone());
                service.persist(&state).unwrap();
            }
            service
                .finish_resource_deletion_locked(&expected.resource.key)
                .await
                .unwrap();
            drop(guard);
            let Response::Resource(replacement) = service
                .handle(
                    APP,
                    Request::RegisterResource(ResourceRegistration {
                        id: "settings".into(),
                        display_name: "Settings".into(),
                        kind: ResourceKind::KeyValue,
                        metadata: BTreeMap::new(),
                    }),
                )
                .await
            else {
                panic!("replacement");
            };
            assert_ne!(replacement.public_key, expected.resource.public_key);
            assert!(matches!(
                service
                    .conditional_kv_read(APP, expected.clone(), "theme".into(), 0, 32768, None)
                    .await,
                Response::Error { .. }
            ));
            let current = KvMutationTarget {
                resource: replacement,
                ..expected
            };
            assert!(matches!(
                service
                    .conditional_kv_mutation(APP, current.clone(), put(b"replacement"))
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            let resume = service.backends.pause_for_conditional_kv_test().await;
            let mut reading =
                Box::pin(service.conditional_kv_read(APP, current, "theme".into(), 0, 32768, None));
            assert!(futures::poll!(reading.as_mut()).is_pending());
            assert_eq!(service.backends.queued_for_conditional_kv_test(), 1);
            drop(reading);
            assert!(
                service.state.try_lock().is_err(),
                "abandoned queued read retains exact target until actual storage retires it"
            );
            resume.send(()).unwrap();
            // Backend read observes the abandoned reply and exits; this lock is
            // the deterministic completion barrier, not a timed sleep.
            drop(service.state.lock().await);
        })
        .catch_unwind()
        .await;
        finish(&service, checked).await;
    }

    #[tokio::test]
    async fn conditional_full_snapshot_equivalence_and_exact_guard() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            let request=|target:KvMutationTarget|Request::KvGetSnapshotIfCurrent {
                expected:target,key:"theme".into(),
            };
            assert_eq!(service.handle(APP,request(expected.clone())).await,
                Response::ValueRange(centeral_sdk::ValueRange {value:None,content_hash:None,total_size:0}));
            let bytes:Vec<u8>=(0..70001).map(|i|(i%251) as u8).collect();
            assert!(matches!(service.conditional_kv_mutation(APP,expected.clone(),put(&bytes)).await,
                Response::KvMutation(KvMutationOutcome::Applied{..})));
            let hash=hex::encode(Sha256::digest(&bytes));
            let snapshot=Response::ValueRange(centeral_sdk::ValueRange {
                value:Some(bytes.clone()),content_hash:Some(hash.clone()),total_size:bytes.len() as u64,
            });
            assert_eq!(service.handle(APP,request(expected.clone())).await,snapshot);
            assert_eq!(service.handle(APP,request(expected.clone())).await,snapshot);
            assert_eq!(get(&service).await,Response::Value(Some(bytes)));
            assert!(matches!(service.handle("other.app",request(expected.clone())).await,Response::Error{..}));
            let mut stale=expected.clone();stale.resource.display_name="stale".into();
            assert!(matches!(service.handle(APP,request(stale)).await,Response::Error{..}));
            assert!(matches!(service.conditional_kv_read(APP,expected.clone(),"theme".into(),0,
                centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES+1,None).await,Response::Error{..}));
            let resume=service.backends.pause_for_conditional_kv_test().await;
            let mut reading=Box::pin(service.handle(APP,request(expected)));
            assert!(futures::poll!(reading.as_mut()).is_pending());
            assert_eq!(service.backends.queued_for_conditional_kv_test(),1);
            drop(reading);
            assert!(service.state.try_lock().is_err());
            resume.send(()).unwrap();
            drop(service.state.lock().await);
        }).catch_unwind().await;
        finish(&service,checked).await;
    }

    #[tokio::test]
    async fn shared_exact_entry_retains_tombstone_and_revision_for_typed_actors() {
        let directory = tempfile::tempdir().unwrap();
        let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            let expected = fixture(&service).await;
            async fn entry(
                service: &CenteralService,
                target: &KvMutationTarget,
            ) -> Option<centeral_core::kv::KvOp> {
                let lifecycle = service.resource_lifecycle_lock(&storage_id(&target.resource.key))
                    .lock_owned().await;
                let state = service.state.clone().lock_owned().await;
                assert!(service.check_conditional_kv(&state, APP, target).is_ok());
                let ownership: crate::backend::CompletionOwnership =
                    Arc::new(std::sync::Mutex::new(Box::new((state, lifecycle))));
                let backends = service.backends.with_completion_ownership(ownership);
                service.materialize_kv_entry_with_backend(&target.resource, "theme", &backends)
                    .await.unwrap_or_else(|_| panic!("exact synthetic entry unavailable"))
            }
            assert!(entry(&service, &expected).await.is_none());
            assert!(matches!(service.conditional_kv_mutation(APP, expected.clone(), put(b"opaque")).await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })));
            let present = entry(&service, &expected).await.unwrap();
            assert_eq!(present.key, "theme");
            assert_eq!(present.value.as_deref(), Some(b"opaque".as_slice()));
            assert_eq!(get(&service).await, Response::Value(Some(b"opaque".to_vec())));
            assert!(matches!(service.conditional_kv_mutation(APP, expected.clone(),
                KvMutation::Delete { key: "theme".into() }).await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })));
            let tombstone = entry(&service, &expected).await.unwrap();
            assert_eq!(tombstone.key, "theme");
            assert!(tombstone.value.is_none());
            assert!(tombstone.revision > present.revision);
            assert_eq!(get(&service).await, Response::Value(None));
        }).catch_unwind().await;
        finish(&service, checked).await;
    }
}
