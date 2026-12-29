/* SPDX-License-Identifier: MIT */
#define _GNU_SOURCE
#include "mysync.h"
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/stat.h>
#include <sys/eventfd.h>
#include <sys/types.h>
#include <arpa/inet.h>
#include <pthread.h>
#include <poll.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <time.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <limits.h>
#include <openssl/evp.h>
#include <openssl/crypto.h>
#include <json-c/json.h>

#define BLOB (3u*1024u*1024u)
#define FRAME (BLOB+4096u+128u+32u)
struct mysync_client {
 struct sockaddr_un address;
 struct stat generation;
 int pin;
 mysync_identity identity;
};
struct mysync_cancel {
 pthread_mutex_t lock;
 int wake, fd, used, requested;
};
struct mysync_buffer { size_t len; uint8_t data[]; };
struct mysync_roster { size_t len; uint8_t ids[]; };

uint32_t mysync_v1_abi_version(void) { return 1; }
mysync_cancel *mysync_v1_cancel_new(void) {
 mysync_cancel *c = calloc(1,sizeof *c);
 if (!c) return NULL;
 c->fd = -1;
 c->wake = eventfd(0,EFD_CLOEXEC|EFD_NONBLOCK);
 if (c->wake < 0) { free(c); return NULL; }
 if (pthread_mutex_init(&c->lock,NULL)) { close(c->wake); free(c); return NULL; }
 return c;
}
void mysync_v1_cancel_request(mysync_cancel *c) {
 if (!c) return;
 pthread_mutex_lock(&c->lock);
 if (!c->requested) {
  uint64_t one=1;
  c->requested=1;
  while (write(c->wake,&one,sizeof one)<0 && errno==EINTR) {}
  if (c->fd>=0) shutdown(c->fd,SHUT_RDWR);
 }
 pthread_mutex_unlock(&c->lock);
}
void mysync_v1_cancel_free(mysync_cancel *c) {
 if (c) { close(c->wake); pthread_mutex_destroy(&c->lock); free(c); }
}
static mysync_status claim(mysync_cancel *c) {
 if (!c) return MYSYNC_OK;
 pthread_mutex_lock(&c->lock);
 mysync_status r = c->used ? MYSYNC_BUSY : c->requested ? MYSYNC_CANCELLED : MYSYNC_OK;
 c->used=1;
 pthread_mutex_unlock(&c->lock);
 return r;
}
static int cancelled(mysync_cancel *c) {
 if (!c) return 0;
 pthread_mutex_lock(&c->lock);
 int r=c->requested;
 pthread_mutex_unlock(&c->lock);
 return r;
}
static void setfd(mysync_cancel *c,int fd) {
 if (!c) return;
 pthread_mutex_lock(&c->lock);
 c->fd=fd;
 if (fd>=0 && c->requested) shutdown(fd,SHUT_RDWR);
 pthread_mutex_unlock(&c->lock);
}
static void disconnect(mysync_cancel *c,int fd) {
 setfd(c,-1);
 if(fd>=0) close(fd);
}
static int64_t nowms(void) {
 struct timespec t;
 if(clock_gettime(CLOCK_MONOTONIC,&t)) return -1;
 return (int64_t)t.tv_sec*1000+t.tv_nsec/1000000;
}
static int ready(mysync_cancel *c,int fd,short events,int64_t end) {
 for (;;) {
  if(cancelled(c)) return 0;
  int64_t now=nowms();
  if(now<0 || now>=end) return 0;
  struct pollfd p[2]={{fd,events,0},{c?c->wake:-1,POLLIN,0}};
  int n=poll(p,2,(int)(end-now));
  if(n<0 && errno==EINTR) continue;
  if(n<=0 || p[1].revents) return 0;
  return !!(p[0].revents&(events|POLLERR|POLLHUP));
 }
}
static int transfer(mysync_cancel *c,int fd,void *data,size_t size,int writing,int64_t end,int *sent) {
 uint8_t *p=data;
 while(size) {
  if(!ready(c,fd,writing?POLLOUT:POLLIN,end)) return 0;
  ssize_t n=writing?send(fd,p,size,MSG_NOSIGNAL):recv(fd,p,size,0);
  if(n<0 && (errno==EINTR || errno==EAGAIN || errno==EWOULDBLOCK)) continue;
  if(n<=0) return 0;
  if(writing && sent) *sent=1;
  p+=n; size-=(size_t)n;
 }
 return 1;
}
static int hex64(const uint8_t *p) {
 for(int i=0;i<64;i++) if(!((p[i]>='0'&&p[i]<='9')||(p[i]>='a'&&p[i]<='f'))) return 0;
 return 1;
}
static int private_type(const struct stat *s,mode_t type) {
 return (s->st_mode&S_IFMT)==type && s->st_uid==geteuid() && !(s->st_mode&077);
}
static int same(const struct stat *a,const struct stat *b) {
 return a->st_ino==b->st_ino && a->st_dev==b->st_dev;
}
static int socket_current(const mysync_client *cl) {
 struct stat s;
 return !lstat(cl->address.sun_path,&s)&&private_type(&s,S_IFSOCK)&&same(&cl->generation,&s);
}
static int discover(mysync_client *cl) {
 char path[PATH_MAX], endpoint[PATH_MAX];
 const char *a=getenv("XDG_RUNTIME_DIR"),*b=getenv("XDG_CONFIG_HOME"),*h=getenv("HOME");
 int n;
 if(a&&a[0]=='/') n=snprintf(path,sizeof path,"%s/centeral",a);
 else if(b&&b[0]=='/') n=snprintf(path,sizeof path,"%s/centeral",b);
 else if(h&&h[0]=='/') n=snprintf(path,sizeof path,"%s/.config/centeral",h);
 else return 0;
 if(n<0 || (size_t)n>=sizeof path) return 0;
 n=snprintf(endpoint,sizeof endpoint,"%s/endpoint.json",path);
 if(n<0 || (size_t)n>=sizeof endpoint) return 0;
 int fd=open(endpoint,O_RDONLY|O_NONBLOCK|O_CLOEXEC|O_NOFOLLOW);
 if(fd<0) return 0;
 struct stat st,st2;
 char raw[4097];
 size_t used=0;
 int ok=0;
 if(!fstat(fd,&st)&&private_type(&st,S_IFREG)&&st.st_size>0&&st.st_size<=4096) {
  while(used<sizeof raw) {
   ssize_t z=read(fd,raw+used,sizeof raw-used);
   if(z<0&&errno==EINTR) continue;
   if(z<0) break;
   if(z==0) {
    ok=used==(size_t)st.st_size && !lstat(endpoint,&st2) &&
       private_type(&st2,S_IFREG)&&same(&st,&st2);
    break;
   }
   used+=(size_t)z;
  }
 }
 close(fd);
 if(!ok) { OPENSSL_cleanse(raw,sizeof raw);return 0; }
 struct json_tokener *tok=json_tokener_new_ex(16);
 if(!tok) { OPENSSL_cleanse(raw,sizeof raw);return 0; }
 json_tokener_set_flags(tok,JSON_TOKENER_STRICT|JSON_TOKENER_VALIDATE_UTF8);
 struct json_object *jo=json_tokener_parse_ex(tok,raw,(int)used),*port=NULL,*token=NULL;
 ok=json_tokener_get_error(tok)==json_tokener_success && jo &&
   json_tokener_get_parse_end(tok)==used && json_object_is_type(jo,json_type_object) &&
   json_object_object_get_ex(jo,"port",&port)&&json_object_is_type(port,json_type_int) &&
   json_object_get_int64(port)>0 && json_object_get_int64(port)<=65535 &&
   json_object_object_get_ex(jo,"token",&token)&&json_object_is_type(token,json_type_string) &&
   json_object_get_string_len(token)==64&&hex64((const uint8_t*)json_object_get_string(token));
 uint8_t digest[32];
 if(ok) {
  const char domain[]="MySync owned local resource endpoint v1";
  unsigned int out=0;
  EVP_MD_CTX *ctx=EVP_MD_CTX_new();
  ok=ctx && EVP_DigestInit_ex(ctx,EVP_sha256(),NULL)==1 &&
    EVP_DigestUpdate(ctx,domain,sizeof domain)==1 &&
    EVP_DigestUpdate(ctx,json_object_get_string(token),64)==1 &&
    EVP_DigestFinal_ex(ctx,digest,&out)==1 && out==32;
  EVP_MD_CTX_free(ctx);
 }
 if(jo) json_object_put(jo);
 json_tokener_free(tok);
 OPENSSL_cleanse(raw,sizeof raw);
 if(!ok) return 0;
 char suffix[25]; const char hex[]="0123456789abcdef";
 for(int i=0;i<12;i++){suffix[2*i]=hex[digest[i]>>4];suffix[2*i+1]=hex[digest[i]&15];}
 suffix[24]=0; OPENSSL_cleanse(digest,sizeof digest);
 cl->address.sun_family=AF_UNIX;
 n=snprintf(cl->address.sun_path,sizeof cl->address.sun_path,"%s/resource-%s.sock",path,suffix);
 if(n<0 || (size_t)n>=sizeof cl->address.sun_path) return 0;
 cl->pin=open(cl->address.sun_path,O_PATH|O_NOFOLLOW|O_CLOEXEC);
 if(cl->pin<0) return 0;
 if(fstat(cl->pin,&cl->generation)||!private_type(&cl->generation,S_IFSOCK)||!socket_current(cl)) {
  close(cl->pin); cl->pin=-1; return 0;
 }
 return 1;
}
static int connection(const mysync_client *cl,mysync_cancel *c,int64_t end) {
 if(cancelled(c)||!socket_current(cl)) return -1;
 int fd=socket(AF_UNIX,SOCK_STREAM|SOCK_CLOEXEC|SOCK_NONBLOCK,0);
 if(fd<0) return -1;
 setfd(c,fd);
 int64_t limit=nowms()+2000;
 if(limit>end) limit=end;
 int rc=connect(fd,(const struct sockaddr*)&cl->address,sizeof cl->address);
 if(rc<0) {
  /* Linux AF_UNIX returns EAGAIN when its listening backlog is full.
     Fail rather than retrying against a potentially changed endpoint. */
  if(errno!=EINPROGRESS || !ready(c,fd,POLLOUT,limit)) goto fail;
  int err=0; socklen_t len=sizeof err;
  if(getsockopt(fd,SOL_SOCKET,SO_ERROR,&err,&len)||err) goto fail;
 }
 struct ucred peer;
 socklen_t len=sizeof peer;
 if(!socket_current(cl)||getsockopt(fd,SOL_SOCKET,SO_PEERCRED,&peer,&len)||
    len!=sizeof peer || peer.uid!=geteuid()||cancelled(c)) goto fail;
 return fd;
fail:
 disconnect(c,fd); return -1;
}
static int identity_read(mysync_cancel *c,int fd,int64_t end,mysync_identity *id) {
 uint8_t wire[132];
 if(!transfer(c,fd,wire,sizeof wire,0,end,NULL)||memcmp(wire,"ORE1",4)||
    !hex64(wire+4)||!hex64(wire+68)) return 0;
 memcpy(id->account,wire+4,64); memcpy(id->device,wire+68,64);
 return 1;
}
void mysync_v1_client_free(mysync_client *cl) {
 if(cl) { if(cl->pin>=0) close(cl->pin); free(cl); }
}
mysync_status mysync_v1_client_open(mysync_cancel *c,mysync_client **out,mysync_identity *id) {
 if(out) *out=NULL;
 if(id) memset(id,0,sizeof *id);
 if(!out||!id) return MYSYNC_INVALID;
 mysync_status r=claim(c);
 if(r!=MYSYNC_OK) return r;
 int64_t end=nowms()+30000;
 mysync_client *cl=calloc(1,sizeof *cl);
 if(!cl) return MYSYNC_INTERNAL;
 cl->pin=-1;
 int fd=-1; uint8_t mode=0;
 if(discover(cl)&&(fd=connection(cl,c,end))>=0&&identity_read(c,fd,end,&cl->identity)&&
    transfer(c,fd,&mode,1,1,end,NULL)&&socket_current(cl)) {
  *out=cl; *id=cl->identity; r=MYSYNC_OK;
 } else {
  r=cancelled(c)?MYSYNC_CANCELLED:MYSYNC_UNAVAILABLE;
  mysync_v1_client_free(cl);
 }
 disconnect(c,fd);
 return r;
}
static int slice_ok(mysync_slice x) { return (!!x.data)==(x.len!=0); }
static int resource_ok(mysync_slice x) {
 if(!slice_ok(x)||x.len<1||x.len>128||
    (x.len==1&&x.data[0]=='.')||(x.len==2&&!memcmp(x.data,"..",2))) return 0;
 for(size_t i=0;i<x.len;i++) {
  uint8_t ch=x.data[i];
  if(!((ch>='a'&&ch<='z')||(ch>='A'&&ch<='Z')||(ch>='0'&&ch<='9')||
       ch=='.'||ch=='_'||ch=='-')) return 0;
 }
 return 1;
}
static int text_ok(mysync_slice s,size_t max) {
 if(!slice_ok(s)||!s.len||s.len>max) return 0;
 for(size_t i=0;i<s.len;) {
  uint32_t cp=s.data[i++], min=0; size_t extra=0;
  if(cp<0x80) {}
  else if(cp>=0xc2&&cp<=0xdf) { cp&=31; extra=1; min=0x80; }
  else if(cp>=0xe0&&cp<=0xef) { cp&=15; extra=2; min=0x800; }
  else if(cp>=0xf0&&cp<=0xf4) { cp&=7; extra=3; min=0x10000; }
  else return 0;
  if(extra>s.len-i) return 0;
  while(extra--) {
   uint8_t b=s.data[i++];
   if((b&0xc0)!=0x80) return 0;
   cp=(cp<<6)|(b&63);
  }
  if(cp<min||cp>0x10ffff||(cp>=0xd800&&cp<=0xdfff)||cp<32||
      (cp>=127&&cp<=159)) return 0;
 }
 return 1;
}
static int blob_ok(mysync_slice s) { return slice_ok(s)&&s.len<=BLOB; }
const uint8_t *mysync_v1_buffer_data(const mysync_buffer *b) {return b?b->data:NULL;}
size_t mysync_v1_buffer_len(const mysync_buffer *b) {return b?b->len:0;}
void mysync_v1_buffer_free(mysync_buffer *b) {
 if(b){OPENSSL_cleanse(b->data,b->len);free(b);}
}
static int read_value(mysync_cancel *c,int fd,int64_t end,mysync_buffer **out) {
 uint32_t wire;
 if(!transfer(c,fd,&wire,4,0,end,NULL)) return 0;
 size_t len=ntohl(wire);
 if(len>BLOB) return 0;
 mysync_buffer *b=malloc(sizeof *b+len);
 if(!b) return 0;
 b->len=len;
 if(!transfer(c,fd,b->data,len,0,end,NULL)) {mysync_v1_buffer_free(b);return 0;}
 *out=b;return 1;
}
static int response_end(mysync_cancel *c,int fd,int64_t end) {
 uint8_t trailing;
 for(;;) {
  if(!ready(c,fd,POLLIN,end)) return 0;
  ssize_t n=recv(fd,&trailing,1,0);
  if(n<0&&(errno==EAGAIN||errno==EWOULDBLOCK||errno==EINTR)) continue;
  return n==0&&!cancelled(c);
 }
}
static mysync_status call(const mysync_client *cl,mysync_cancel *c,uint8_t op,size_t count,const mysync_slice *args,mysync_buffer **out) {
 if(out) *out=NULL;
 if(!cl) return MYSYNC_INVALID;
 mysync_status r=claim(c);
 if(r!=MYSYNC_OK) return r;
 int64_t end=nowms()+30000;
 int fd=connection(cl,c,end),sent=0;
 r=MYSYNC_UNAVAILABLE;
 mysync_identity id;
 mysync_buffer *value=NULL;
 if(fd<0 || !identity_read(c,fd,end,&id)) goto finish;
 if(memcmp(&id,&cl->identity,sizeof id)) { r=MYSYNC_ACCOUNT_CHANGED; goto finish; }
 if(!socket_current(cl)) goto finish;
 uint8_t mode[65]={2};
 memcpy(mode+1,cl->identity.account,64);
 uint32_t size=1;
 for(size_t i=0;i<count;i++) size+=(uint32_t)args[i].len+4;
 if(size>FRAME) {r=MYSYNC_INVALID;goto finish;}
 uint32_t wire=htonl(size);
 if(!transfer(c,fd,mode,sizeof mode,1,end,&sent)||
    !transfer(c,fd,&wire,4,1,end,&sent)||
    !transfer(c,fd,&op,1,1,end,&sent)) goto finish;
 for(size_t i=0;i<count;i++) {
  wire=htonl((uint32_t)args[i].len);
  if(!transfer(c,fd,&wire,4,1,end,&sent)||
     !transfer(c,fd,(void*)args[i].data,args[i].len,1,end,&sent)) goto finish;
 }
 uint8_t status;
 if(!transfer(c,fd,&status,1,0,end,NULL)) goto finish;
 if(status==0) r=MYSYNC_REJECTED;
 else if(status==1&&(op==1||op==3||op==4)) r=MYSYNC_OK;
 else if(status==3&&op==2) r=MYSYNC_ABSENT;
 else if(status==2&&(op==2||op==5||op==6||op==7)&&read_value(c,fd,end,&value)) r=MYSYNC_OK;
 if(r!=MYSYNC_UNAVAILABLE&&!response_end(c,fd,end)) r=MYSYNC_UNKNOWN;
finish:
 if(r==MYSYNC_UNAVAILABLE) r=sent?MYSYNC_UNKNOWN:cancelled(c)?MYSYNC_CANCELLED:r;
 disconnect(c,fd);
 if(r==MYSYNC_OK&&out) *out=value;
 else mysync_v1_buffer_free(value);
 return r;
}
mysync_status mysync_v1_resource_register(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b) {
 if(!resource_ok(a)||!text_ok(b,128)) return MYSYNC_INVALID;
 mysync_slice v[]={a,b};return call(cl,c,1,2,v,NULL);
}
mysync_status mysync_v1_resource_get(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b,mysync_buffer **out) {
 if(out)*out=NULL;
 if(!out||!resource_ok(a)||!text_ok(b,4096)) return MYSYNC_INVALID;
 mysync_slice v[]={a,b};return call(cl,c,2,2,v,out);
}
mysync_status mysync_v1_resource_put(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b,mysync_slice d) {
 if(!resource_ok(a)||!text_ok(b,4096)||!blob_ok(d)) return MYSYNC_INVALID;
 mysync_slice v[]={a,b,d};return call(cl,c,3,3,v,NULL);
}
mysync_status mysync_v1_resource_delete(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b) {
 if(!resource_ok(a)||!text_ok(b,4096)) return MYSYNC_INVALID;
 mysync_slice v[]={a,b};return call(cl,c,4,2,v,NULL);
}
mysync_status mysync_v1_resource_seal(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b,mysync_buffer **out) {
 if(out)*out=NULL;
 if(!out||!resource_ok(a)||!blob_ok(b)) return MYSYNC_INVALID;
 mysync_slice v[]={a,b};return call(cl,c,5,2,v,out);
}
mysync_status mysync_v1_resource_open(const mysync_client *cl,mysync_cancel *c,mysync_slice a,mysync_slice b,mysync_buffer **out) {
 if(out)*out=NULL;
 if(!out||!resource_ok(a)||!blob_ok(b)||!b.len) return MYSYNC_INVALID;
 mysync_slice v[]={a,b};return call(cl,c,6,2,v,out);
}
mysync_status mysync_v1_roster(const mysync_client *cl,mysync_cancel *c,mysync_roster **out) {
 if(out)*out=NULL;
 if(!out||!cl) return MYSYNC_INVALID;
 mysync_buffer *b=NULL;
 mysync_status r=call(cl,c,7,0,NULL,&b);
 if(r!=MYSYNC_OK) return r;
 size_t len=b->len>=2?(size_t)b->data[0]*256+b->data[1]:0;
 int valid=len>=1&&len<=128&&b->len==2+len*64, local=0;
 for(size_t i=0;valid&&i<len;i++) {
  const uint8_t *p=b->data+2+i*64;
  if(!hex64(p)||(i&&memcmp(p-64,p,64)>=0)) valid=0;
  if(!memcmp(p,cl->identity.device,64)) local++;
 }
 if(!valid||local!=1) r=MYSYNC_UNKNOWN;
 else {
  mysync_roster *list=malloc(sizeof *list+len*64);
  if(!list) r=MYSYNC_INTERNAL;
  else {list->len=len;memcpy(list->ids,b->data+2,len*64);*out=list;}
 }
 mysync_v1_buffer_free(b);return r;
}
size_t mysync_v1_roster_len(const mysync_roster *r){return r?r->len:0;}
mysync_status mysync_v1_roster_id(const mysync_roster *r,size_t i,uint8_t id[64]) {
 if(id)memset(id,0,64);
 if(!r||!id||i>=r->len)return MYSYNC_INVALID;
 memcpy(id,r->ids+i*64,64);return MYSYNC_OK;
}
void mysync_v1_roster_free(mysync_roster *r){free(r);}
