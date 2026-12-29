/* SPDX-License-Identifier: MIT */
/* Test-only direct public ABI consumer, not a shipped executable or CLI. */
#define _GNU_SOURCE
#include "mysync.h"
#include <dlfcn.h>
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static mysync_slice bytes(const void *data, size_t len) {
    mysync_slice value = {data, len}; return value;
}
static mysync_slice text(const char *data) { return bytes(data, strlen(data)); }
static void match_buffer(mysync_buffer *buffer, const void *data, size_t len) {
    assert(buffer && mysync_v1_buffer_len(buffer) == len);
    if (len) assert(memcmp(mysync_v1_buffer_data(buffer), data, len) == 0);
    mysync_v1_buffer_free(buffer);
}

int main(void) {
    assert(mysync_v1_abi_version() == 1);
    const char *expected_library = getenv("MYSYNC_EXPECTED_LIBRARY");
    Dl_info library;
    assert(expected_library && dladdr((void *)(uintptr_t)&mysync_v1_abi_version, &library));
    char *loaded_library = realpath(library.dli_fname, NULL);
    assert(loaded_library && strcmp(loaded_library, expected_library) == 0);
    free(loaded_library);
    mysync_client *client = NULL;
    mysync_identity identity;
    assert(mysync_v1_client_open(NULL, &client, &identity) == MYSYNC_OK && client);
    for (size_t i = 0; i < 64; ++i) {
        assert(identity.account[i] == 'a' && identity.device[i] == 'b');
    }
    mysync_roster *roster = NULL;
    uint8_t id[64];
    assert(mysync_v1_roster(client, NULL, &roster) == MYSYNC_OK && roster);
    assert(mysync_v1_roster_len(roster) == 1);
    assert(mysync_v1_roster_id(roster, 0, id) == MYSYNC_OK);
    assert(memcmp(id, identity.device, sizeof id) == 0);
    mysync_v1_roster_free(roster);

    mysync_slice resource = text("fixture"), key = text("original");
    assert(mysync_v1_resource_register(client, NULL, resource, text("Owned fixture")) == MYSYNC_OK);
    assert(mysync_v1_resource_register(client, NULL, resource, text("Owned fixture")) == MYSYNC_OK);
    mysync_buffer *buffer = NULL;
    assert(mysync_v1_resource_get(client, NULL, resource, key, &buffer) == MYSYNC_ABSENT && !buffer);
    assert(mysync_v1_resource_put(client, NULL, resource, key, bytes(NULL, 0)) == MYSYNC_OK);
    assert(mysync_v1_resource_get(client, NULL, resource, key, &buffer) == MYSYNC_OK);
    match_buffer(buffer, NULL, 0); buffer = NULL;

    const size_t length = 70001;
    uint8_t *payload = malloc(length); assert(payload);
    for (size_t i = 0; i < length; ++i) payload[i] = (uint8_t)(i % 251);
    assert(mysync_v1_resource_put(client, NULL, resource, key, bytes(payload, length)) == MYSYNC_OK);
    assert(mysync_v1_resource_get(client, NULL, resource, key, &buffer) == MYSYNC_OK);
    match_buffer(buffer, payload, length); buffer = NULL;
    free(payload);

    const uint8_t opaque[] = {0, 255, 128, 1};
    mysync_buffer *sealed = NULL;
    assert(mysync_v1_resource_seal(client, NULL, resource, bytes(opaque, sizeof opaque), &sealed) == MYSYNC_OK && sealed);
    assert(mysync_v1_resource_open(client, NULL, resource,
        bytes(mysync_v1_buffer_data(sealed), mysync_v1_buffer_len(sealed)), &buffer) == MYSYNC_OK);
    match_buffer(buffer, opaque, sizeof opaque); buffer = NULL;
    mysync_v1_buffer_free(sealed);

    assert(mysync_v1_resource_delete(client, NULL, resource, key) == MYSYNC_OK);
    assert(mysync_v1_resource_get(client, NULL, resource, key, &buffer) == MYSYNC_ABSENT && !buffer);
    mysync_cancel *cancel = mysync_v1_cancel_new(); assert(cancel);
    mysync_v1_cancel_request(cancel); roster = NULL;
    assert(mysync_v1_roster(client, cancel, &roster) == MYSYNC_CANCELLED && !roster);
    mysync_v1_cancel_free(cancel);

    /* Parent now retires the actual initial server and rebinds the same
       account at the same discovery location with a different generation. */
    puts("ready"); fflush(stdout);
    assert(getchar() == 'x');
    mysync_status changed = mysync_v1_roster(client, NULL, &roster);
    assert((changed == MYSYNC_UNAVAILABLE || changed == MYSYNC_ACCOUNT_CHANGED) && !roster);
    mysync_v1_client_free(client);
    return 0;
}
