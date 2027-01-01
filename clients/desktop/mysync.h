/* SPDX-License-Identifier: MIT */
#ifndef MYSYNC_H
#define MYSYNC_H
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct mysync_client mysync_client;
typedef struct mysync_cancel mysync_cancel;
typedef struct mysync_buffer mysync_buffer;
typedef struct mysync_roster mysync_roster;
typedef struct { const uint8_t *data; size_t len; } mysync_slice;
typedef struct { uint8_t account[64], device[64]; } mysync_identity;
typedef int32_t mysync_status;
enum {
 MYSYNC_OK=0, MYSYNC_ABSENT=1, MYSYNC_REJECTED=2, MYSYNC_UNKNOWN=3,
 MYSYNC_UNAVAILABLE=4, MYSYNC_INVALID=5, MYSYNC_CANCELLED=6,
 MYSYNC_ACCOUNT_CHANGED=7, MYSYNC_BUSY=8, MYSYNC_INTERNAL=9
};
uint32_t mysync_v1_abi_version(void);
/* MyPass only. Uses the authenticated provider SDK with fixed application,
 * resource and own-account scope. Identity is read-only, timeout 5 seconds. */
mysync_status mysync_v1_vault_identity(mysync_identity *);
/* Takes ownership of a connected, dedicated Unix stream fd even on error.
 * account is 64 lowercase hex bytes. fields=0 live, fields=1 MPFLD3.
 * Receive the full roster/snapshot stream before sending one framed value
 * and half-closing the write side. EOF before the first length byte after
 * the terminator returns CANCELLED (discovery). Deadline 60 seconds.
 * UNKNOWN may have committed. Never replay without reconciling first. */
mysync_status mysync_v1_vault_exchange(mysync_slice account, int fd, uint32_t fields);
mysync_cancel *mysync_v1_cancel_new(void);
void mysync_v1_cancel_request(mysync_cancel *);
void mysync_v1_cancel_free(mysync_cancel *);
mysync_status mysync_v1_client_open(mysync_cancel *, mysync_client **, mysync_identity *);
void mysync_v1_client_free(mysync_client *);
/* Only an admitted keyboard app may offer a 128-byte lowerhex proof.
 * OK means native offer accepted, not a remote clipboard-data receipt. */
mysync_status mysync_v1_keyboard_offer(const mysync_client *, mysync_cancel *, mysync_slice);
mysync_status mysync_v1_roster(const mysync_client *, mysync_cancel *, mysync_roster **);
size_t mysync_v1_roster_len(const mysync_roster *);
mysync_status mysync_v1_roster_id(const mysync_roster *, size_t, uint8_t id[64]);
void mysync_v1_roster_free(mysync_roster *);
mysync_status mysync_v1_resource_register(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice);
/* Read-only, before registration. OK returns a provider-issued ODR1 value
 * (at most 768 bytes). Validate its fields against the expected owner and
 * resource on this client generation. Never substitute a KV value or cache.
 * Release successful output with mysync_v1_buffer_free. */
mysync_status mysync_v1_resource_describe(const mysync_client *, mysync_cancel *, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_resource_get(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_resource_put(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_slice);
mysync_status mysync_v1_resource_delete(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice);
mysync_status mysync_v1_resource_seal(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_resource_open(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
/* Exact historical MyMail owner capability. The provider derives the
 * actual installed principal. These constants cannot name another app or
 * resource. Enrollment input is the strict typed control object alone;
 * opcode must match its command. No generic Request is accepted. */
enum {
 MYSYNC_MAIL_CREDENTIALS=1, MYSYNC_MAIL_SETTINGS=2,
 MYSYNC_MAIL_DEVICES_OWN=7, MYSYNC_MAIL_DEVICES_APP_DATA=8,
 MYSYNC_MAIL_ENROLL_CAPTURE=16, MYSYNC_MAIL_ENROLL_PREPARE_OWNER=17,
 MYSYNC_MAIL_ENROLL_PENDING=18, MYSYNC_MAIL_ENROLL_OFFER=19,
 MYSYNC_MAIL_ENROLL_ACCEPT=20, MYSYNC_MAIL_ENROLL_STATUS=21,
 MYSYNC_MAIL_ENROLL_RETIRE=22, MYSYNC_MAIL_ENROLL_LOOKUP_OPERATION=23,
 MYSYNC_MAIL_ENROLL_LOOKUP_REVIEW=24, MYSYNC_MAIL_ENROLL_RECOVER_OPERATION=25,
 MYSYNC_MAIL_ENROLL_RECOVER_REVIEW=26, MYSYNC_MAIL_ENROLL_RETIRE_RECOVERED=27
};
mysync_status mysync_v1_mail_register_app(const mysync_client *, mysync_cancel *);
mysync_status mysync_v1_mail_register_resource(const mysync_client *, mysync_cancel *, uint32_t);
mysync_status mysync_v1_mail_get(const mysync_client *, mysync_cancel *, uint32_t, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_mail_put(const mysync_client *, mysync_cancel *, uint32_t, mysync_slice, mysync_slice);
/* Explicit first seed; original provider checks all historical credential keys
 * absent under the same owner/resource/queue admission. No generic selector. */
mysync_status mysync_v1_mail_seed_credentials(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice);
mysync_status mysync_v1_mail_seal(const mysync_client *, mysync_cancel *, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_mail_open(const mysync_client *, mysync_cancel *, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_mail_devices(const mysync_client *, mysync_cancel *, uint32_t, mysync_buffer **);
mysync_status mysync_v1_mail_session(const mysync_client *, mysync_cancel *, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_mail_session_peer(const mysync_client *, mysync_cancel *, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_mail_enrollment(const mysync_client *, mysync_cancel *, uint32_t, mysync_slice, mysync_buffer **);
const uint8_t *mysync_v1_buffer_data(const mysync_buffer *);
size_t mysync_v1_buffer_len(const mysync_buffer *);
void mysync_v1_buffer_free(mysync_buffer *);
/* Control's fixed portable resource. The returned roster belongs to the same
 * retained connection and account, not an ambient/new client. Empty expected
 * account is {NULL,0}, otherwise exact 64-byte lowerhex. Only one operation may
 * run concurrently per handle. A canceled or uncertain active frame retires
 * the original connection; never retry/rebind automatically. Close sends the
 * original close frame; free drops the original socket after callers join.
 * Each operation owns a distinct one-use cancellation token. */
typedef struct mysync_control_portable mysync_control_portable;
mysync_status mysync_v1_control_portable_open(const mysync_client *, mysync_cancel *, mysync_slice expected_account, mysync_control_portable **, mysync_roster **);
mysync_status mysync_v1_control_portable_read(const mysync_control_portable *, mysync_cancel *, mysync_slice key, mysync_buffer **);
mysync_status mysync_v1_control_portable_write(const mysync_control_portable *, mysync_cancel *, mysync_slice key, mysync_slice value);
/* First event requires a full snapshot; Changed coalesces accepted remote
 * writer indexes; ReconcileTimeout requests the bounded safety snapshot.
 * Keep a separate local mode-5 handle for this wait, cancel it before free. */
enum { MYSYNC_CONTROL_HEAD_INITIAL=1, MYSYNC_CONTROL_HEAD_CHANGED=2, MYSYNC_CONTROL_HEAD_RECONCILE_TIMEOUT=3 };
mysync_status mysync_v1_control_portable_wait_heads(const mysync_control_portable *, mysync_cancel *, uint8_t *event);
mysync_status mysync_v1_control_portable_close(const mysync_control_portable *, mysync_cancel *);
void mysync_v1_control_portable_free(mysync_control_portable *);
/* MyFM fixed linked-folder operations. No public role/app/endpoint or generic
 * Request. Unused slices must be {NULL,0}; unused number fields must be zero.
 * IDs are exact original account_device[.opaque] receipts. Write data is raw
 * borrowed bytes (1..256KiB), not hex. Thumbnail always uses edge128.
 * OK mode8 frame header is the exact JSON result value, not an envelope.
 * Error frames contain exact provider state/error; may be returned alongside
 * non-OK status. Raw views borrow the frame until freed. One original request
 * per call; after potential mutation any transport uncertainty is UNKNOWN.
 * The caller must never retry an uncertain operation automatically. */
typedef struct mysync_folder_frame mysync_folder_frame;
typedef struct mysync_folder_host mysync_folder_host;
typedef struct mysync_folder_browse mysync_folder_browse;
enum {
 MYSYNC_FOLDER_ROOTS=1, MYSYNC_FOLDER_LIST=2, MYSYNC_FOLDER_STAT=3,
 MYSYNC_FOLDER_READ=4, MYSYNC_FOLDER_CREATE=5, MYSYNC_FOLDER_RENAME=6,
 MYSYNC_FOLDER_TRUNCATE=7, MYSYNC_FOLDER_WRITE=8, MYSYNC_FOLDER_DELETE=9,
 MYSYNC_FOLDER_TRASH=10, MYSYNC_FOLDER_RESTORE=11, MYSYNC_FOLDER_MOUNT=12,
 MYSYNC_FOLDER_UNMOUNT=13, MYSYNC_FOLDER_THUMBNAIL=14, MYSYNC_FOLDER_DIGEST=15
};
typedef struct {
 uint32_t kind;
 mysync_slice id, name, mime, parent, version;
 uint64_t offset, length, size;
} mysync_folder_query;
mysync_status mysync_v1_folder_request(const mysync_client *, mysync_cancel *,
 const mysync_folder_query *, mysync_slice raw, mysync_folder_frame **);
mysync_slice mysync_v1_folder_frame_header(const mysync_folder_frame *);
mysync_slice mysync_v1_folder_frame_raw(const mysync_folder_frame *);
void mysync_v1_folder_frame_free(mysync_folder_frame *);
/* One original retained host. Host next waits idle without polling; cancel
 * shuts down that original socket. Each command has one-use cancellation
 * token, and no concurrent command on a handle. Reply uses exact original
 * request_id and corresponding provider-validated host result DTO, never
 * a path or generic operation. An UNKNOWN settlement may follow local host
 * effects; do not replay it. An idle terminal error retires the original.
 * Free only after all calls using the handle/token have joined. */
mysync_status mysync_v1_folder_host_open(const mysync_client *, mysync_cancel *,
 mysync_folder_host **, mysync_folder_frame **error);
mysync_status mysync_v1_folder_host_next(const mysync_folder_host *, mysync_cancel *, mysync_folder_frame **);
mysync_status mysync_v1_folder_host_reply(const mysync_folder_host *, mysync_cancel *, uint64_t request_id,
 mysync_slice result_json, mysync_slice raw, mysync_folder_frame **);
void mysync_v1_folder_host_free(mysync_folder_host *);
/* Reviewed READ/copy capability is separate from broad device operations.
 * All returned metadata are exact typed catalog/reply/ack/close envelopes.
 * Open returns catalog_begin; next consumes pages through catalog_end.
 * Refresh/selection use same retained catalog; exact returned ReadSelection
 * (not an arbitrary remote path), and a new original durable operation id.
 * The v1 catalog has no wake capability; v2 is explicit.
 * ACK only after actual caller/model/file consumption, not on frame receipt.
 * Close is local terminal receipt, not peer worker join. Catalog-only handle
 * may simply be freed. Every command uses original connection and a distinct
 * one-use cancellation token; free only after active worker join. */
enum {
 MYSYNC_BROWSE_LIST=1, MYSYNC_BROWSE_STAT=2, MYSYNC_BROWSE_OPEN_COPY=3,
 MYSYNC_BROWSE_READ_COPY=4, MYSYNC_BROWSE_FINISH_COPY=5, MYSYNC_BROWSE_CLOSE_COPY=6
};
typedef struct {
 uint32_t kind;
 mysync_slice handle,cursor;
 uint64_t offset;
 uint32_t length;
} mysync_folder_browse_query;
mysync_status mysync_v1_folder_browse_open(const mysync_client *, mysync_cancel *,
 mysync_folder_browse **, mysync_folder_frame **begin);
/* Explicit reviewed wake v2. Never falls back to v1. Wake returns the
 * actual typed reason/state for the exact selected peer and request ID;
 * an unobserved transport result is UNKNOWN, not another wake attempt. */
mysync_status mysync_v1_folder_browse_open_v2(const mysync_client *, mysync_cancel *,
 mysync_folder_browse **, mysync_folder_frame **begin);
mysync_status mysync_v1_folder_browse_wake(const mysync_folder_browse *, mysync_cancel *,
 mysync_slice device_id,mysync_slice request_id,mysync_folder_frame **);
mysync_status mysync_v1_folder_browse_catalog_next(const mysync_folder_browse *, mysync_cancel *, mysync_folder_frame **);
mysync_status mysync_v1_folder_browse_refresh(const mysync_folder_browse *, mysync_cancel *, mysync_folder_frame **begin);
mysync_status mysync_v1_folder_browse_select(const mysync_folder_browse *, mysync_cancel *,
 mysync_slice selected_catalog_json,mysync_slice operation_namespace,uint64_t sequence,mysync_folder_frame **);
mysync_status mysync_v1_folder_browse_request(const mysync_folder_browse *, mysync_cancel *,
 uint64_t request_id,const mysync_folder_browse_query *,mysync_folder_frame **);
mysync_status mysync_v1_folder_browse_ack(const mysync_folder_browse *, mysync_cancel *, uint64_t request_id,mysync_folder_frame **);
mysync_status mysync_v1_folder_browse_close(const mysync_folder_browse *, mysync_cancel *, mysync_folder_frame **);
void mysync_v1_folder_browse_free(mysync_folder_browse *);
/* Control linked-file actor (modes 6/7; separate from portable sync).
 * Every call uses the original verified client generation and a distinct
 * one-use cancellation token. Start borrows the exact original regular
 * readable source fd until return; it never closes or reopens caller data.
 * OK from Start/Cancel means original actor admission/cancel request only,
 * not receiver completion. Unknown or cancellation after admission requires
 * status of the original offer; never replay or allocate another offer.
 * Roster device name/platform slices are borrowed until roster_free.
 * A durable receipt only establishes its exact explicit phase. */
typedef struct mysync_control_file_roster mysync_control_file_roster;
typedef struct { uint8_t id[64]; mysync_slice name,platform; uint8_t local; } mysync_control_file_device;
typedef struct { uint8_t offer_id[32],account[64],device[64]; uint64_t size; uint8_t sha256[64]; uint64_t acknowledged; uint32_t phase; } mysync_control_file_receipt;
typedef struct { uint32_t kind; uint8_t offer_id[32],cancellation_requested,cancellation_dispatched,has_receipt; mysync_control_file_receipt receipt; } mysync_control_file_observation;
/* v2 output keeps the v1 struct unchanged. When base.kind=3, only
 * failure is valid, and base.has_receipt=0; this is a durable negative
 * original reservation, not a remote receipt or replay permission. */
typedef struct { uint8_t offer_id[32],account[64],device[64]; uint64_t size; uint8_t sha256[64],reason,pending,exhausted,free; } mysync_control_file_failure;
typedef struct { mysync_control_file_observation base; mysync_control_file_failure failure; } mysync_control_file_observation_v2;
enum { MYSYNC_CONTROL_FILE_NOT_ADMITTED=3 };
enum { MYSYNC_CONTROL_FILE_FAILURE_OWNER=1,MYSYNC_CONTROL_FILE_FAILURE_CANCELLED=2,MYSYNC_CONTROL_FILE_FAILURE_JOURNAL=3,MYSYNC_CONTROL_FILE_FAILURE_LANES=4,MYSYNC_CONTROL_FILE_FAILURE_SOURCE=5,MYSYNC_CONTROL_FILE_FAILURE_STORAGE=6 };
typedef struct { mysync_slice id,name; uint64_t size; mysync_slice sha256; } mysync_control_file_offer;
enum { MYSYNC_CONTROL_FILE_RETAINED=1,MYSYNC_CONTROL_FILE_DURABLE=2 };
enum { MYSYNC_CONTROL_FILE_PREPARED=0,MYSYNC_CONTROL_FILE_AWAITING_ACCEPTANCE=1,MYSYNC_CONTROL_FILE_SENDING=2,MYSYNC_CONTROL_FILE_FINISH_DISPATCHED=3,MYSYNC_CONTROL_FILE_RECEIVER_SAVED_CLEANUP_PENDING=4,MYSYNC_CONTROL_FILE_COMPLETED=5,MYSYNC_CONTROL_FILE_LOCAL_STOPPED_REMOTE_UNCONFIRMED=6,MYSYNC_CONTROL_FILE_UNRESOLVED=7 };
mysync_status mysync_v1_control_file_roster(const mysync_client *,mysync_cancel *,mysync_control_file_roster **);
size_t mysync_v1_control_file_roster_len(const mysync_control_file_roster *);
mysync_status mysync_v1_control_file_roster_owner(const mysync_control_file_roster *,uint8_t (*out)[64]);
mysync_status mysync_v1_control_file_roster_device(const mysync_control_file_roster *,size_t,mysync_control_file_device *);
void mysync_v1_control_file_roster_free(mysync_control_file_roster *);
mysync_status mysync_v1_control_file_review(const mysync_client *,mysync_cancel *,mysync_slice owner,mysync_slice device,uint8_t (*review)[64]);
mysync_status mysync_v1_control_file_status(const mysync_client *,mysync_cancel *,mysync_slice owner,mysync_slice device,mysync_slice offer,mysync_control_file_observation *);
mysync_status mysync_v1_control_file_status_v2(const mysync_client *,mysync_cancel *,mysync_slice owner,mysync_slice device,mysync_slice offer,mysync_control_file_observation_v2 *);
mysync_status mysync_v1_control_file_start(const mysync_client *,mysync_cancel *,mysync_slice owner,mysync_slice device,mysync_slice review,const mysync_control_file_offer *,int source_fd);
mysync_status mysync_v1_control_file_cancel(const mysync_client *,mysync_cancel *,mysync_slice owner,mysync_slice device,mysync_slice offer);
#ifdef __cplusplus
}
#endif
#endif
