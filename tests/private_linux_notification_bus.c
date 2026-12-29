/* SPDX-License-Identifier: MIT
 * Test-only owned session bus; never uses an ambient notification server.
 * Build: cc -O2 -Wall -Wextra -Werror private_linux_notification_bus.c
 *             $(pkg-config --cflags --libs dbus-1) -o private-notify-bus
 * Run: private-notify-bus EXACT_NATIVE_TEST_ELF
 */
#define _POSIX_C_SOURCE 200809L
#include <dbus/dbus.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define NAME "org.freedesktop.Notifications"
#define OBJECT "/org/freedesktop/Notifications"

struct expected {
    const char *app, *icon, *title, *body;
    int urgency, expiry;
};
static const struct expected expected[] = {
    {"mysync.fixture", "", "low", "Unicode café", 0, -1},
    {"mysync.fixture", "", "normal", "Unicode café", 1, -1},
    {"mysync.fixture", "", "critical", "Unicode café", 2, -1},
    {"Centeral", "centeral", "Centeral", "A linked device requested a sync.", -1, 5000},
    {"mysync.fixture", "", "delayed", "Unicode café", -1, -1},
    {"mysync.fixture", "", "denied", "Unicode café", -1, -1},
};

static bool string_arg(DBusMessageIter *it, const char *want) {
    const char *value = NULL;
    if (dbus_message_iter_get_arg_type(it) != DBUS_TYPE_STRING) return false;
    dbus_message_iter_get_basic(it, &value);
    return value && !strcmp(value, want) && dbus_message_iter_next(it);
}

static bool valid_notify(DBusMessage *m, unsigned index) {
    if (index >= sizeof expected / sizeof expected[0] ||
        !dbus_message_has_signature(m, "susssasa{sv}i") ||
        !dbus_message_has_path(m, OBJECT) ||
        !dbus_message_is_method_call(m, NAME, "Notify")) return false;
    const struct expected *e = &expected[index];
    DBusMessageIter it, array, entry, variant;
    dbus_uint32_t replaces;
    dbus_int32_t expiry;
    if (!dbus_message_iter_init(m, &it) || !string_arg(&it,e->app)) return false;
    dbus_message_iter_get_basic(&it,&replaces);
    if (replaces || !dbus_message_iter_next(&it) || !string_arg(&it,e->icon) ||
        !string_arg(&it,e->title) || !string_arg(&it,e->body)) return false;
    dbus_message_iter_recurse(&it,&array);
    if (dbus_message_iter_get_arg_type(&array) != DBUS_TYPE_INVALID ||
        !dbus_message_iter_next(&it)) return false;
    dbus_message_iter_recurse(&it,&array);
    if (e->urgency < 0) {
        if (dbus_message_iter_get_arg_type(&array) != DBUS_TYPE_INVALID) return false;
    } else {
        if (dbus_message_iter_get_arg_type(&array) != DBUS_TYPE_DICT_ENTRY) return false;
        dbus_message_iter_recurse(&array,&entry);
        if (!string_arg(&entry,"urgency") ||
            dbus_message_iter_get_arg_type(&entry) != DBUS_TYPE_VARIANT) return false;
        dbus_message_iter_recurse(&entry,&variant);
        unsigned char value;
        if (dbus_message_iter_get_arg_type(&variant) != DBUS_TYPE_BYTE) return false;
        dbus_message_iter_get_basic(&variant,&value);
        if (value != e->urgency || dbus_message_iter_next(&variant) ||
            dbus_message_iter_next(&entry) || dbus_message_iter_next(&array)) return false;
    }
    if (!dbus_message_iter_next(&it)) return false;
    dbus_message_iter_get_basic(&it,&expiry);
    return expiry == e->expiry && !dbus_message_iter_next(&it);
}

static void retire(pid_t p) {
    if (p <= 0) return;
    int status;
    if (waitpid(p,&status,WNOHANG) != 0) return;
    kill(p,SIGTERM);
    for (unsigned i=0;i<50;i++) {
        if (waitpid(p,&status,WNOHANG) != 0) return;
        nanosleep(&(struct timespec){0,100000000},NULL);
    }
    kill(p,SIGKILL); /* only a child of this synthetic test */
    (void)waitpid(p,&status,0);
}

static long long now_ms(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC,&t) != 0) return 0;
    return (long long)t.tv_sec*1000+t.tv_nsec/1000000;
}

int main(int argc, char **argv) {
    if (argc != 2) { fputs("expected exact native test ELF\n",stderr); return 2; }
    int pipefd[2], result=1, child_status=0;
    pid_t daemon=-1, child=-1;
    unsigned count=0;
    DBusConnection *conn=NULL;
    DBusError error=DBUS_ERROR_INIT;
    if (pipe(pipefd) != 0) return 1;
    daemon=fork();
    if (daemon == 0) {
        close(pipefd[0]);
        if (dup2(pipefd[1],STDOUT_FILENO) < 0) _exit(127);
        close(pipefd[1]);
        execlp("dbus-daemon","dbus-daemon","--session","--nofork","--print-address=1",(char *)NULL);
        _exit(127);
    }
    close(pipefd[1]);
    if (daemon < 0) { close(pipefd[0]); return 1; }
    char address[1024]={0};
    size_t offset=0;
    bool complete=false;
    long long expiry=now_ms()+5000;
    while (offset+1 < sizeof address && now_ms() < expiry) {
        struct pollfd ready={pipefd[0],POLLIN,0};
        if (poll(&ready,1,100) < 0) break;
        if (!(ready.revents&POLLIN)) continue;
        if (read(pipefd[0],address+offset,1) != 1) break;
        if (address[offset]=='\n') { address[offset]=0;complete=true;break; }
        offset++;
    }
    close(pipefd[0]);
    if (!complete || strncmp(address,"unix:",5)) goto out;
    conn=dbus_connection_open_private(address,&error);
    if (!conn) goto out;
    dbus_connection_set_exit_on_disconnect(conn,FALSE);
    if (!dbus_bus_register(conn,&error) ||
        dbus_bus_request_name(conn,NAME,DBUS_NAME_FLAG_DO_NOT_QUEUE,&error) !=
        DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER) goto out;
    child=fork();
    if (child == 0) {
        if (setenv("DBUS_SESSION_BUS_ADDRESS",address,1) != 0 ||
            setenv("MYSYNC_PRIVATE_NOTIFICATION_TEST","1",1) != 0) _exit(127);
        execl(argv[1],argv[1],"--ignored","--exact",
              "desktop_notifications::tests::private_session_notify_contract","--nocapture",(char *)NULL);
        _exit(127);
    }
    if (child < 0) goto out;
    expiry=now_ms()+20000;
    while (now_ms() < expiry && dbus_connection_read_write(conn,100)) {
        DBusMessage *m;
        while ((m=dbus_connection_pop_message(conn)) != NULL) {
            if (dbus_message_get_type(m) != DBUS_MESSAGE_TYPE_METHOD_CALL) {
                dbus_message_unref(m);continue;
            }
            if (!valid_notify(m,count)) { dbus_message_unref(m);goto out; }
            DBusMessage *reply;
            if (count==4) nanosleep(&(struct timespec){2,300000000},NULL);
            if (count==5) reply=dbus_message_new_error(m,NAME ".FixtureDenied","synthetic refusal");
            else {
                dbus_uint32_t id=100+count;
                reply=dbus_message_new_method_return(m);
                if (reply && !dbus_message_append_args(reply,DBUS_TYPE_UINT32,&id,DBUS_TYPE_INVALID)) {
                    dbus_message_unref(reply);reply=NULL;
                }
            }
            dbus_message_unref(m);
            if (!reply) goto out;
            bool sent=dbus_connection_send(conn,reply,NULL);
            dbus_message_unref(reply);
            if (!sent) goto out;
            dbus_connection_flush(conn);count++;
        }
        if (waitpid(child,&child_status,WNOHANG)==child) {
            child=-1;
            if (WIFEXITED(child_status) && WEXITSTATUS(child_status)==0 &&
                count==sizeof expected/sizeof expected[0]) result=0;
            break;
        }
    }
out:
    if (conn) { dbus_connection_close(conn);dbus_connection_unref(conn); }
    dbus_error_free(&error);
    retire(child);retire(daemon);
    if (!result) puts("EXACT_PRIVATE_NOTIFICATION_WIRE_PASS 6 (delayed and refusal; NUL not sent)");
    else fprintf(stderr,"Private synthetic notification fixture failed (calls=%u)\n",count);
    return result;
}
