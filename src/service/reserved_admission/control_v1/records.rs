// SPDX-License-Identifier: GPL-3.0-only
//! Separate one-use application record lane. This provider handles opaque
//! app envelopes only. It does not establish an app key, issue OAuth grants,
//! persist message payloads or expose them on the generic event queue.
use super::*;
use centeral_sdk::protocol::{
    EnrollmentDirectionV1 as Flow, OwnedRecordActionV1 as Action, OwnedRecordChannelV1 as Channel,
    OwnedRecordPhaseV1 as PublicPhase, OwnedRecordStatusV1 as Status,
};
mod lane;
use lane::{Lane, Stage};

pub(in crate::service) const PROTOCOL: &str = "centeral.owned-record.v1";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service) struct Wire {
    channel: Channel,
    change: Change,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Open,
    Accept,
    Write { sequence: u64, sealed: Vec<u8> },
    Ack { sequence: u64 },
}

#[derive(Clone)]
pub(super) struct Entry {
    channel: Channel,
    pub(super) peer: String,
    pub(super) generation: u64,
    lane: Lane,
}

fn valid_channel(c: &Channel, r: &ControlReceipt) -> bool {
    let p = &r.proposal;
    if c.proposal != *p
        || !proposal_valid(p)
        || !c.operation.is_valid()
        || c.operation.namespace == p.operation.namespace
        || !valid_pairing_generation(&c.initiator_review)
        || !valid_pairing_generation(&c.responder_review)
    {
        return false;
    }
    match r.admission.role {
        Role::Initiator => {
            r.phase == ReviewPhase::PeerAccepted
                && r.local_review_revision == c.initiator_review
                && r.peer_review_revision.as_ref() == Some(&c.responder_review)
        }
        Role::Responder => {
            r.phase == ReviewPhase::LocalAccepted
                && r.local_review_revision == c.responder_review
                && r.peer_review_revision.is_none()
        }
    }
}

fn guard<'a>(
    svc: &'a CenteralService,
    s: &ServiceState,
    app: &str,
    r: &ControlReceipt,
) -> Result<local_integration::ActivePackageGrant<'a>, ()> {
    let a = &r.admission;
    let peer = decode_public_key(&a.peer_device).map_err(|_| ())?;
    let id = &r.proposal.id;
    let gate = local_integration::owned_record_grant(svc, s, app, &a.peer_device, a.role)
        .map_err(|_| ())?;
    let row = s.session_routes.reserved.rows.get(id).ok_or(())?;
    if !svc.enrollment_control.records_enabled()
        || !valid_pairing_generation(&a.owner_epoch)
        || !CenteralService::app_accepts_protocol(s, app, PROTOCOL)
        || !svc
            .enrollment_control
            .record_capability
            .supports(&peer, a.peer_transport_generation)
        || local_capture(svc, s, app, peer, a.role, gate.revision()).as_ref() != Some(a)
        || row.phase != Phase::Open
        || !row_current(svc, row, a, gate.revision())
        || receipt(id, row, a).as_ref() != Some(r)
    {
        return Err(());
    }
    Ok(gate)
}

fn transition(old: Option<&Entry>, r: &ControlReceipt, w: &Wire, local: bool) -> Result<Entry, ()> {
    if !valid_channel(&w.channel, r) {
        return Err(());
    }
    let a = &r.admission;
    let initiator = a.role == Role::Initiator;
    let actor_is_initiator = local == initiator;
    let sender = actor_is_initiator == (r.proposal.direction == Flow::InitiatorSends);
    if matches!(w.change, Change::Open) {
        if !actor_is_initiator || old.is_some() {
            return Err(());
        }
        return Ok(Entry {
            channel: w.channel.clone(),
            peer: a.peer_device.clone(),
            generation: a.peer_transport_generation,
            lane: Lane::new(initiator),
        });
    }
    let mut next = old.ok_or(())?.clone();
    if next.channel != w.channel
        || next.peer != a.peer_device
        || next.generation != a.peer_transport_generation
    {
        return Err(());
    }
    match &w.change {
        Change::Accept if !actor_is_initiator => next.lane.accept(local)?,
        Change::Write { sequence, sealed } if sender => {
            next.lane.record(*sequence, sealed, local)?
        }
        Change::Ack { sequence } if !sender => next.lane.acknowledge(*sequence)?,
        _ => return Err(()),
    }
    Ok(next)
}

fn status(entry: &Entry, r: &ControlReceipt) -> Result<Status, ()> {
    if !valid_channel(&entry.channel, r)
        || entry.peer != r.admission.peer_device
        || entry.generation != r.admission.peer_transport_generation
    {
        return Err(());
    }
    let receiving =
        (r.admission.role == Role::Responder) == (r.proposal.direction == Flow::InitiatorSends);
    Ok(Status {
        channel: entry.channel.clone(),
        committed: entry.lane.committed,
        phase: match entry.lane.stage {
            Stage::Opening => PublicPhase::Opening,
            Stage::Pending => PublicPhase::Pending,
            Stage::Ready => PublicPhase::Ready,
        },
        outstanding: if !receiving && entry.lane.pending.is_some() {
            Some(entry.lane.committed.checked_add(1).ok_or(())?)
        } else {
            None
        },
        pending: if receiving {
            entry.lane.pending.clone()
        } else {
            None
        },
    })
}

fn prepare(runtime: &Transient, r: &ControlReceipt, w: &Wire, local: bool) -> Result<Entry, ()> {
    if matches!(w.change, Change::Open)
        && (runtime.lanes.len() >= MAX_RESERVED_ROWS
            || runtime.lanes.values().any(|e| {
                e.channel.proposal.app_id == w.channel.proposal.app_id
                    && e.channel.proposal.initiator_device == w.channel.proposal.initiator_device
                    && e.channel.operation == w.channel.operation
            }))
    {
        return Err(());
    }
    transition(runtime.lanes.get(&r.proposal.id), r, w, local)
}

pub(in crate::service) async fn receive(svc: &CenteralService, peer: [u8; 32], wire: Wire) {
    if !svc.enrollment_control.records_enabled() {
        return;
    }
    let s = svc.state.lock().await;
    let Some(target) = incoming_route(svc, &s, peer) else {
        return;
    };
    let p = &wire.channel.proposal;
    let Some(row) = s.session_routes.reserved.rows.get(&p.id) else {
        return;
    };
    if row.peer_device != hex::encode(peer)
        || row.live_generation != Some(target.generation)
        || row.owner.account != target.account
    {
        return;
    }
    let Some(caller) = original_caller(svc, &p.id, row) else {
        return;
    };
    let role = match row.direction {
        Direction::Outgoing => Role::Initiator,
        Direction::Incoming => Role::Responder,
    };
    let Some(a) = row_admission(&caller, &s, row, role) else {
        return;
    };
    let Some(r) = receipt(&p.id, row, &a) else {
        return;
    };
    let Ok(_guard) = guard(&caller, &s, &p.app_id, &r) else {
        return;
    };
    let Ok(mut runtime) = svc.enrollment_control.transient.lock() else {
        return;
    };
    if let Ok(next) = prepare(&runtime, &r, &wire, false) {
        runtime.lanes.insert(p.id.clone(), next);
    }
}

async fn request(
    svc: &CenteralService,
    app: &str,
    r: &ControlReceipt,
    action: Action,
) -> Result<Status, ()> {
    let a = &r.admission;
    let id = &r.proposal.id;
    let wire = match action {
        Action::Inspect => {
            let s = svc.state.lock().await;
            let _guard = guard(svc, &s, app, r)?;
            let runtime = svc.enrollment_control.transient.lock().map_err(|_| ())?;
            return status(runtime.lanes.get(id).ok_or(())?, r);
        }
        Action::Open { operation } => Wire {
            channel: Channel {
                proposal: r.proposal.clone(),
                initiator_review: r.local_review_revision.clone(),
                responder_review: r.peer_review_revision.clone().ok_or(())?,
                operation,
            },
            change: Change::Open,
        },
        Action::Accept { channel } => Wire {
            channel,
            change: Change::Accept,
        },
        Action::Write {
            channel,
            sequence,
            sealed,
        } => Wire {
            channel,
            change: Change::Write { sequence, sealed },
        },
        Action::Acknowledge { channel, sequence } => Wire {
            channel,
            change: Change::Ack { sequence },
        },
    };
    {
        let s = svc.state.lock().await;
        let _guard = guard(svc, &s, app, r)?;
        let runtime = svc.enrollment_control.transient.lock().map_err(|_| ())?;
        prepare(&runtime, r, &wire, true)?;
    }
    let peer = decode_public_key(&a.peer_device).map_err(|_| ())?;
    let frame = PeerFrame::OwnedRecordV1 {
        record: Box::new(wire.clone()),
    };
    let (bytes, _permit) = svc
        .serialize_peer_value(&frame, "owned record too large")
        .await
        .map_err(|_| ())?;
    let network = svc.network.as_ref().ok_or(())?;
    let reservation = network
        .reserve_shared(peer, Some(a.peer_transport_generation), bytes)
        .await
        .map_err(|_| ())?;
    let (pending, result) = {
        let s = svc.state.lock().await;
        let _guard = guard(svc, &s, app, r)?;
        let accounts = svc.peer_accounts.read().unwrap_or_else(|e| e.into_inner());
        let target = PeerReplayRequest {
            peer,
            generation: a.peer_transport_generation,
            account: a.account.clone(),
            sessions: false,
        };
        if !own_device_generation_authorized(
            &s,
            &target,
            accounts.get(&peer),
            svc.file_payload_received_hello.observed(&peer),
        ) || !svc
            .enrollment_control
            .record_capability
            .supports(&peer, target.generation)
        {
            return Err(());
        }
        let mut runtime = svc.enrollment_control.transient.lock().map_err(|_| ())?;
        let next = prepare(&runtime, r, &wire, true)?;
        let result = status(&next, r)?;
        let pending = reservation.commit().map_err(|_| ())?;
        runtime.lanes.insert(id.clone(), next);
        (pending, result)
    };
    pending.wait().await.map_err(|_| ())?;
    Ok(result)
}

pub(in crate::service) async fn handle(
    svc: &CenteralService,
    app: &str,
    r: Box<ControlReceipt>,
    action: Box<Action>,
) -> Response {
    if svc.enrollment_control.records_enabled() {
        if let Ok(Ok(status)) =
            tokio::time::timeout(SEND_DEADLINE, request(svc, app, &r, *action)).await
        {
            return Response::OwnedRecordV1(Box::new(status));
        }
    }
    rejected("owned_record", "record operation unavailable or uncertain")
}
