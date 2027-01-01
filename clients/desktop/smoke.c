/* SPDX-License-Identifier: MIT */
#include "mysync.h"
#include <assert.h>
int main(void) {
 assert(mysync_v1_abi_version()==1);
 mysync_buffer *description=0;
 assert(mysync_v1_resource_describe(NULL,NULL,(mysync_slice){NULL,0},&description)==MYSYNC_INVALID);
 assert(!description);
 mysync_cancel *cancel=mysync_v1_cancel_new();
 assert(cancel);
 mysync_v1_cancel_request(cancel);
 mysync_client *client=0;
 mysync_identity identity;
 assert(mysync_v1_client_open(cancel,&client,&identity)==MYSYNC_CANCELLED);
 assert(!client);
 assert(mysync_v1_client_open(cancel,&client,&identity)==MYSYNC_BUSY);
 mysync_v1_cancel_free(cancel);
 return 0;
}
