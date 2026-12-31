/* Fixtures execute the same Rust FFI and shared C envelope policy. No driver. */
#include <assert.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../../../kernel-open/nvidia/ioctl_policy.h"
static pthread_mutex_t nv_rs_version_mtx = PTHREAD_MUTEX_INITIALIZER;
void nv_rs_version_lock(void) { pthread_mutex_lock(&nv_rs_version_mtx); }
void nv_rs_version_unlock(void) { pthread_mutex_unlock(&nv_rs_version_mtx); }
static pthread_mutex_t nv_rs_vbios_pool_mtx = PTHREAD_MUTEX_INITIALIZER;
void nv_rs_vbios_pool_lock(void) { pthread_mutex_lock(&nv_rs_vbios_pool_mtx); }
void nv_rs_vbios_pool_unlock(void) { pthread_mutex_unlock(&nv_rs_vbios_pool_mtx); }
extern size_t nv_rs_device_size(void), nv_rs_file_size(void);
extern int nv_rs_device_init(void *),nv_rs_file_open(void *,void *),nv_rs_file_close(void *,void *);
extern int nv_rs_nested_copy_error(uint32_t,uint8_t*,size_t,bool);
extern int nv_rs_rm_preflight(void*,void*,uint32_t,uint8_t*,size_t);
extern int nv_rs_nested_plan(uint32_t,const uint8_t*,size_t,uint64_t*,size_t*);
extern int nv_rs_rm_ioctl(void*,void*,uint32_t,uint8_t*,size_t,uint8_t*,size_t);
extern int nv_rs_ioctl(void *,void *,uint32_t,uint8_t *,size_t);
struct region {void *pointer;size_t length;bool read,write;};
static struct region regions[3];static unsigned reads,writes;
static int user_copy(void *kernel,uint64_t pointer,size_t length,bool output){
    for(unsigned i=0;i<3;i++){
        uintptr_t base=(uintptr_t)regions[i].pointer;
        if(pointer>=base&&pointer-base<=regions[i].length&&length<=regions[i].length-(pointer-base)){
            if(output?!regions[i].write:!regions[i].read)return -14;
            if(output){memcpy((void*)(uintptr_t)pointer,kernel,length);writes++;}
            else{memcpy(kernel,(void*)(uintptr_t)pointer,length);reads++;}return 0;
        }
    }return -14;
}
static int call(void*d,void*f,unsigned command,void*argument){
    struct nv_rs_request request;struct nv_rs_xfer xfer;uint8_t bytes[NV_RS_OUTER_MAX];
    uint64_t nested_pointer=0;size_t nested_size=0;uint8_t*nested=NULL;
    int status=nv_rs_plan(command,(uintptr_t)argument,NULL,&request);
    if(status==1){if(user_copy(&xfer,(uintptr_t)argument,sizeof(xfer),false))return -14;status=nv_rs_plan(command,(uintptr_t)argument,&xfer,&request);}
    if(status)return status;
    if(user_copy(bytes,request.pointer,request.size,false))return -14;
    bool rm=request.command==0x29||request.command==0x2a||request.command==0x2b;
    if(rm){status=nv_rs_rm_preflight(d,f,request.command,bytes,request.size);if(status<0)return status;if(status==1){status=0;goto output;}status=nv_rs_nested_plan(request.command,bytes,request.size,&nested_pointer,&nested_size);if(status==-75){status=nv_rs_nested_copy_error(request.command,bytes,request.size,false);goto output;}if(status)return status;
        if(nested_size>1024*1024)return -12;
        if(nested_size){nested=malloc(nested_size);assert(nested);if(user_copy(nested,nested_pointer,nested_size,false)){status=nv_rs_nested_copy_error(request.command,bytes,request.size,false);nested_size=0;goto output;}}
        status=nv_rs_rm_ioctl(d,f,request.command,bytes,request.size,nested,nested_size);
    }else status=nv_rs_ioctl(d,f,request.command,bytes,request.size);
output:
    if(nested_size&&user_copy(nested,nested_pointer,nested_size,true))status=nv_rs_nested_copy_error(request.command,bytes,request.size,true);
    if(user_copy(bytes,request.pointer,request.size,true))status=-14;
    free(nested);return status;
}
struct version {uint32_t cmd,reply;char text[64];};
static unsigned ioc(unsigned nr,size_t size){return _IOC(_IOC_READ|_IOC_WRITE,'F',nr,size);}
static void direct(void*p,size_t length){regions[0]=(struct region){p,length,true,true};regions[1]=(struct region){0};regions[2]=(struct region){0};reads=writes=0;}
static uint32_t get32(uint8_t*p){uint32_t value;memcpy(&value,p,4);return value;}
int main(void){
    unsigned fixtures=0;void*d=calloc(1,nv_rs_device_size());void*f=calloc(1,nv_rs_file_size());void*g=calloc(1,nv_rs_file_size());assert(d&&f&&g);assert(!nv_rs_device_init(d));assert(!nv_rs_file_open(d,f));assert(!nv_rs_file_open(d,g));
    struct version version={.cmd='2'};memset(version.text,0x5a,64);direct(&version,sizeof(version));assert(!call(d,f,ioc(210,72),&version));assert(version.reply==1&&!strcmp(version.text,"580.178.04")&&version.text[63]==0x5a);fixtures++;
    version.cmd=0;direct(&version,72);assert(!call(d,f,ioc(210,72),&version));fixtures++;
    version.cmd='1';strcpy(version.text,"580.999.99");assert(!call(d,f,ioc(210,72),&version));fixtures++;
    version.cmd=0;memset(version.text,'X',64);assert(call(d,f,ioc(210,72),&version)==-22);assert(version.reply==1&&!strcmp(version.text,"580.999.99")&&version.text[63]==0);fixtures++;
    struct version v_g={.cmd='2'};memset(v_g.text,0x5a,64);direct(&v_g,sizeof(v_g));assert(!call(d,g,ioc(210,72),&v_g));assert(v_g.reply==1&&!strcmp(v_g.text,"580.178.04")&&v_g.text[63]==0x5a);
    v_g.cmd=0;strcpy(v_g.text,"620.73.04");assert(!call(d,g,ioc(210,72),&v_g));
    v_g.cmd='2';memset(v_g.text,0,64);assert(!call(d,g,ioc(210,72),&v_g));assert(!strcmp(v_g.text,"620.73.04"));
    assert(!nv_rs_file_close(d,g));assert(!nv_rs_file_open(d,g));
    v_g.cmd='2';memset(v_g.text,0,64);assert(!call(d,g,ioc(210,72),&v_g));assert(!strcmp(v_g.text,"580.178.04"));
    direct(&version,72);version.cmd=0;strcpy(version.text,"580.178.04");assert(!call(d,f,ioc(210,72),&version));fixtures++;
    version.cmd=99;strcpy(version.text,"580.178.04");assert(!call(d,f,ioc(210,72),&version));fixtures++;
    uint8_t saved[72];memcpy(saved,&version,72);direct(&version,72);assert(call(d,f,ioc(210,71),&version)==-22);assert(!memcmp(saved,&version,72));fixtures++;
    direct(&version,71);assert(call(d,f,ioc(210,72),&version)==-14&&reads==0);fixtures++;
    direct(&version,72);regions[0].write=false;assert(call(d,f,ioc(210,72),&version)==-14&&reads==1&&writes==0);fixtures++;
    direct(&version,72);assert(call(d,f,_IOC(3,'X',210,72),&version)==-25&&reads==0);fixtures++;
    assert(call(d,f,_IOC(1,'F',210,72),&version)==-22&&reads==0);fixtures++;
    struct nv_rs_xfer xfer={210,72,(uintptr_t)&version};regions[0]=(struct region){&xfer,16,true,true};regions[1]=(struct region){&version,72,true,true};reads=writes=0;assert(!call(d,f,ioc(211,16),&xfer)&&reads==2&&writes==1);fixtures++;
    reads=0;xfer.size=16385;assert(call(d,f,ioc(211,16),&xfer)==-22&&reads==1);fixtures++;
    reads=0;xfer.size=72;xfer.command=211;assert(call(d,f,ioc(211,16),&xfer)==-22&&reads==1);fixtures++;
    reads=0;assert(call(d,f,ioc(211,15),&xfer)==-22&&reads==0);fixtures++;
    xfer.command=210;xfer.size=72;xfer.pointer=UINT64_MAX;reads=0;assert(call(d,f,ioc(211,16),&xfer)==-14&&reads==1);fixtures++;
    uint8_t event[16]={0};event[0]=7;event[8]=9;direct(event,16);assert(!call(d,f,ioc(206,16),event)&&get32(event+12)==0);assert(!call(d,g,ioc(206,16),event)&&get32(event+12)==0x1a);fixtures++;
    assert(!call(d,g,ioc(207,16),event)&&get32(event+12)==0);assert(!call(d,g,ioc(207,16),event)&&get32(event+12)==0x28);fixtures++;
    assert(!call(d,f,ioc(206,16),event)&&get32(event+12)==0);assert(!nv_rs_file_close(d,f));assert(!nv_rs_file_open(d,f));assert(!call(d,f,ioc(207,16),event)&&get32(event+12)==0x28);fixtures++;
    uint8_t control[32]={0};control[8]=1;control[11]=0xde;memset(control+16,0xff,12);control[12]=1;direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x56&&reads==1);fixtures++;
    direct(control,32);assert(call(d,f,ioc(99,32),control)==-25);fixtures++;
    uint8_t scratch_request[48]={0};direct(scratch_request,48);assert(!call(d,f,ioc(43,48),scratch_request)&&get32(scratch_request+40)==0);uint32_t scratch_root=get32(scratch_request+8);
    uint8_t nested_params[8]={1,2,3,4,5,6,7,8};
    memset(control,0,sizeof(control));control[8]=1;control[11]=0xde;memcpy(control,&scratch_root,4);memcpy(control+4,&scratch_root,4);uint64_t pointer=(uintptr_t)nested_params;uint32_t length=8;memcpy(control+16,&pointer,8);memcpy(control+24,&length,4);
    direct(control,32);regions[1]=(struct region){nested_params,8,true,true};assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x56&&reads==2&&writes==2);assert(nested_params[0]==1);fixtures++;
    direct(control,32);regions[1]=(struct region){nested_params,7,true,true};assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1e&&reads==1);fixtures++;
    direct(control,32);regions[1]=(struct region){nested_params,8,true,false};assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x56);fixtures++;
    pointer=UINT64_MAX;memcpy(control+16,&pointer,8);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1e&&reads==1);fixtures++;
    pointer=0;memcpy(control+16,&pointer,8);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1f&&reads==1);fixtures++;
    pointer=(uintptr_t)nested_params;length=1024*1024+1;memcpy(control+16,&pointer,8);memcpy(control+24,&length,4);direct(control,32);assert(call(d,f,ioc(42,32),control)==-12&&reads==1);fixtures++;
    uint8_t allocation[48]={0};uint32_t cls=0xc3b5;memcpy(allocation+12,&cls,4);memcpy(allocation+16,&pointer,8);allocation[44]=0xa5;direct(allocation,48);regions[1]=(struct region){nested_params,8,true,true};assert(!call(d,f,ioc(43,48),allocation)&&get32(allocation+40)==0x23&&allocation[44]==0xa5&&reads==2);fixtures++;
    memset(allocation,0,sizeof(allocation));cls=0xc3b5;memcpy(allocation+12,&cls,4);direct(allocation,48);assert(!call(d,f,ioc(43,48),allocation)&&get32(allocation+40)==0x23&&reads==1);fixtures++;
    memset(allocation,0,sizeof(allocation));cls=0xc36f;memcpy(allocation+12,&cls,4);direct(allocation,48);assert(!call(d,f,ioc(43,48),allocation)&&get32(allocation+40)==0x1f&&reads==1);fixtures++;
    uint8_t release[16]={0};direct(release,16);assert(!call(d,f,ioc(41,16),release)&&get32(release+12)==0x33);fixtures++;
    uint8_t root_request[48]={0};direct(root_request,48);assert(!call(d,f,ioc(43,48),root_request)&&get32(root_request+40)==0&&get32(root_request+12)==0x41);uint32_t root=get32(root_request+8);assert(root);fixtures++;
    memset(control,0,sizeof(control));control[8]=1;control[11]=0xde;memcpy(control,&root,4);memcpy(control+4,&root,4);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x56);fixtures++;
    direct(control,32);assert(!call(d,g,ioc(42,32),control)&&get32(control+28)==0x23);fixtures++;
    memset(event,0,16);memcpy(event,&root,4);event[8]=44;direct(event,16);assert(!call(d,f,ioc(206,16),event)&&get32(event+12)==0);fixtures++;
    memset(release,0,sizeof(release));memcpy(release,&root,4);memcpy(release+8,&root,4);uint32_t ignored_parent=0xfeedface;memcpy(release+4,&ignored_parent,4);direct(release,16);assert(!call(d,f,ioc(41,16),release)&&get32(release+12)==0);fixtures++;
    direct(event,16);assert(!call(d,f,ioc(207,16),event)&&get32(event+12)==0x28);fixtures++;
    direct(release,16);assert(!call(d,f,ioc(41,16),release)&&get32(release+12)==0x33);fixtures++;
    memset(root_request,0,48);direct(root_request,48);assert(!call(d,f,ioc(43,48),root_request)&&get32(root_request+40)==0);root=get32(root_request+8);assert(!nv_rs_file_close(d,f));assert(!nv_rs_file_open(d,f));memcpy(control,&root,4);memcpy(control+4,&root,4);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x23);fixtures++;
    uint32_t null_commands[]={0,0x20800000,0x4000};
    for(unsigned c=0;c<3;c++)for(unsigned variant=0;variant<4;variant++){
        memset(control,0,32);uint32_t bad=0xdeadbeef,flags=variant==3,sz=variant?4:0;uint64_t address=variant>=2?UINT64_MAX:0;
        memcpy(control,&bad,4);memcpy(control+4,&bad,4);memcpy(control+8,&null_commands[c],4);memcpy(control+12,&flags,4);memcpy(control+16,&address,8);memcpy(control+24,&sz,4);memset(control+28,0xa5,4);
        uint8_t expected[32];memcpy(expected,control,32);memset(expected+28,0,4);direct(control,32);
        assert(!call(d,f,ioc(42,32),control)&&!memcmp(control,expected,32)&&reads==1&&writes==1);fixtures++;
    }
    uint8_t legacy[32]={0};direct(legacy,32);assert(!call(d,f,ioc(43,32),legacy)&&get32(legacy+28)==0);uint32_t legacy_root=get32(legacy+8);assert(legacy_root&&get32(legacy+12)==0x41);fixtures++;
    memset(release,0,16);memcpy(release,&legacy_root,4);memcpy(release+8,&legacy_root,4);direct(release,16);assert(!call(d,f,ioc(41,16),release)&&get32(release+12)==0);fixtures++;
    memset(legacy,0,32);cls=0xc3b5;pointer=(uintptr_t)nested_params;memcpy(legacy+12,&cls,4);memcpy(legacy+16,&pointer,8);direct(legacy,32);regions[1]=(struct region){nested_params,8,true,true};assert(!call(d,f,ioc(43,32),legacy)&&get32(legacy+28)==0x23&&reads==2);fixtures++;
    direct(legacy,31);assert(call(d,f,ioc(43,31),legacy)==-22&&reads==1);fixtures++;
    memset(root_request,0,48);direct(root_request,48);assert(!call(d,f,ioc(43,48),root_request)&&get32(root_request+40)==0);root=get32(root_request+8);
    uint8_t query[16];memset(query,0xa5,16);memcpy(query,&root,4);uint32_t query_index=2;memcpy(query+4,&query_index,4);
    memset(control,0,32);uint32_t query_cmd=0xd02;pointer=(uintptr_t)query;length=16;memcpy(control,&root,4);memcpy(control+4,&root,4);memcpy(control+8,&query_cmd,4);memcpy(control+16,&pointer,8);memcpy(control+24,&length,4);
    direct(control,32);regions[1]=(struct region){query,16,true,false};assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1e&&get32(query+8)==0xa5a5a5a5);fixtures++;
    uint32_t missing=0xfffffff0;memcpy(query,&missing,4);direct(control,32);regions[1]=(struct region){query,16,true,false};assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x57&&get32(query+8)==0xa5a5a5a5);fixtures++;
    memcpy(control+4,&missing,4);pointer=UINT64_MAX;memcpy(control+16,&pointer,8);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1e&&reads==1);fixtures++;
    memset(control,0,4);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x23&&reads==1);fixtures++;
    length=15;memcpy(control+24,&length,4);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x23&&reads==1);fixtures++;
    memcpy(control,&root,4);direct(control,32);assert(!call(d,f,ioc(42,32),control)&&get32(control+28)==0x1f&&reads==1);fixtures++;
    memset(root_request,0,48);uint32_t requested_id=0x2468ab02,ignored_new=0xdeadbeef;memcpy(root_request,&requested_id,4);memcpy(root_request+8,&ignored_new,4);direct(root_request,48);assert(!call(d,f,ioc(43,48),root_request)&&get32(root_request+40)==0&&get32(root_request+8)==requested_id);fixtures++;
    memset(root_request+8,0,4);direct(root_request,48);assert(!call(d,g,ioc(43,48),root_request)&&get32(root_request+40)==0x19);fixtures++;
    memset(release,0,16);memcpy(release,&requested_id,4);memcpy(release+8,&requested_id,4);direct(release,16);assert(!call(d,f,ioc(41,16),release)&&get32(release+12)==0);fixtures++;
    uint8_t cards[147];memset(cards,0xa5,sizeof(cards));direct(cards,sizeof(cards));assert(!call(d,f,ioc(200,sizeof(cards)),cards));for(unsigned i=0;i<144;i++)assert(cards[i]==0);assert(cards[144]==0xa5&&cards[146]==0xa5);fixtures++;
    direct(cards,1);assert(!call(d,f,ioc(200,1),cards));fixtures++;
    assert(!nv_rs_file_close(d,f));assert(!nv_rs_file_close(d,g));free(g);free(f);free(d);printf("{\"host_ffi_fixtures_passed\":%u,\"kernel_loaded\":false}\n",fixtures);return 0;
}
