// Linked POSIX smoke test. All values are synthetic.
#define _POSIX_C_SOURCE 200809L
#include "mypass_local_v2.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#ifdef NDEBUG
#error "Vault test requires assertions"
#endif

static uint8_t client[16], session[16], reply[256];

static size_t call(uint8_t op, const void *body, size_t len, uint8_t status, size_t payload) {
    static uint8_t sequence;
    uint8_t frame[256] = {MYPASS_LOCAL_ABI_MAJOR}, lease[16];
    assert(len <= sizeof(frame)-MYPASS_LOCAL_HEADER_BYTES);
    memset(frame+2, ++sequence, 16);
    memcpy(frame+18, session, 16);
    uint64_t deadline = mypass_local_v2_now_ms()+120000;
    for (int i = 0; i < 8; i++) frame[34+i] = (uint8_t)(deadline >> (8*i));
    frame[42] = op;
    if (op == MYPASS_CREATE || (op >= MYPASS_INSERT && op <= MYPASS_RESTORE) ||
        op == MYPASS_MIGRATE_COPY) memset(frame+43, op+128, 16);
    if (len) memcpy(frame+MYPASS_LOCAL_HEADER_BYTES, body, len);
    assert(mypass_local_v2_submit(client, frame, MYPASS_LOCAL_HEADER_BYTES+len) == MYPASS_OK);
    size_t n = 0;
    int32_t rc;
    while ((rc = mypass_local_v2_poll(client, session, frame+2, lease, &n)) == MYPASS_PENDING) {
        assert(mypass_local_v2_now_ms() < deadline);
        nanosleep(&(struct timespec){0, 1000000}, NULL);
    }
    assert(rc == MYPASS_OK && (payload == SIZE_MAX || n == 36+payload) && n <= sizeof(reply));
    assert(mypass_local_v2_reply_copy(lease, reply, n) == MYPASS_OK);
    assert(mypass_local_v2_reply_free(lease) == MYPASS_OK);
    assert(memcmp(reply, frame+2, 16) == 0);
    assert(memcmp(reply+16, (uint8_t[4]){status}, 4) == 0);
    if (op == MYPASS_CREATE || op == MYPASS_UNLOCK) memcpy(session, reply+20, 16);
    if (status == MYPASS_COMMITTED && payload == 49)
        assert(memcmp(reply+36, frame+43, 16) == 0 && reply[84] == 0);
    return n - 36;
}

// Synthetic login only. The fixed creation operation ID is the sync origin.
#define LOGIN(value) "{\"login\":{\"title\":\"Pair test\",\"origin\":\"example.test\",\"username\":\"fixture\",\"password\":\"" value "\"}}"
int main(int argc, char **argv) {
    assert(argc == 3 && argv[1][0] == '/');
    const char *op = argv[2], pass[] = "test fixture only";
    const char before[] = LOGIN("first"), after[] = LOGIN("second");
    assert(mypass_local_v2_open((uint8_t *)argv[1], strlen(argv[1]), client, session) == MYPASS_OK);
    if (!strcmp(op,"create")) {
        call(MYPASS_CREATE, pass, sizeof(pass)-1, MYPASS_COMMITTED, 0);
    } else {
        call(MYPASS_UNLOCK, pass, sizeof(pass)-1, MYPASS_OK, 0);
        size_t n = call(MYPASS_LIVE, NULL, 0, MYPASS_OK, SIZE_MAX);
        if (!n) {
            n = call(MYPASS_TRASH, NULL, 0, MYPASS_OK, SIZE_MAX);
            if (!strcmp(op,"add")) {
                assert(!n);
                call(MYPASS_INSERT, before, sizeof(before)-1, MYPASS_COMMITTED, 49);
            } else {
                assert(!strcmp(op,"state"));
                assert(!n || (n==41 && reply[68]==1));
                puts(n ? "deleted" : "empty");
            }
        } else {
            assert(n == 41 && reply[68] == 0);
            uint8_t ref[32+sizeof(after)-1];
            memcpy(ref,reply+36,32);
            n = call(MYPASS_READ_LOCAL, ref, 32, MYPASS_OK, SIZE_MAX);
            int first = n==sizeof(before)-1 && !memcmp(reply+36,before,n);
            assert(first || (n==sizeof(after)-1 && !memcmp(reply+36,after,n)));
            if (!strcmp(op,"edit")) {
                assert(first);
                memcpy(ref+32,after,sizeof(after)-1);
                call(MYPASS_REPLACE,ref,sizeof(ref),MYPASS_COMMITTED,49);
            } else if (!strcmp(op,"delete")) {
                assert(!first);
                call(MYPASS_DELETE,ref,32,MYPASS_COMMITTED,49);
            } else {
                assert(!strcmp(op,"state"));
                puts(first ? "first" : "second");
            }
        }
    }
    assert(mypass_local_v2_close_join(client)==MYPASS_OK);
}
