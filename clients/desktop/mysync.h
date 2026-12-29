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
mysync_status mysync_v1_resource_get(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_resource_put(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_slice);
mysync_status mysync_v1_resource_delete(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice);
mysync_status mysync_v1_resource_seal(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
mysync_status mysync_v1_resource_open(const mysync_client *, mysync_cancel *, mysync_slice, mysync_slice, mysync_buffer **);
const uint8_t *mysync_v1_buffer_data(const mysync_buffer *);
size_t mysync_v1_buffer_len(const mysync_buffer *);
void mysync_v1_buffer_free(mysync_buffer *);
#ifdef __cplusplus
}
#endif
#endif
