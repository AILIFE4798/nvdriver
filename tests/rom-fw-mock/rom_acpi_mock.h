#ifndef NV_RS_ROM_ACPI_MOCK_H
#define NV_RS_ROM_ACPI_MOCK_H
#ifndef NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_HOST_FIXTURE
#endif
#include "../dma-mock/dma_mock.h"
#undef kfree
typedef void *acpi_handle;
typedef unsigned acpi_status;
#define ACPI_ALLOCATE_BUFFER (~(size_t)0)
#define ACPI_TYPE_INTEGER 1
#define ACPI_TYPE_BUFFER 3
#define ACPI_FAILURE(status) ((status)!=0)
struct acpi_buffer {size_t length;void *pointer;};
union acpi_object {u32 type;struct {u32 type;u64 value;} integer;struct {u32 type;u32 length;unsigned char *pointer;} buffer;};
struct acpi_object_list {u32 count;union acpi_object *pointer;};
static unsigned acpi_mode,acpi_calls,acpi_live;
#define ACPI_HANDLE(device) ((void)(device),acpi_mode==0?NULL:(void*)1)
static inline int in_interrupt(void){return acpi_mode==6;}
static inline int irqs_disabled(void){return 0;}
static inline int in_atomic(void){return 0;}
static acpi_status acpi_evaluate_object(acpi_handle handle,const char *name,struct acpi_object_list *input,struct acpi_buffer *output)
{
    union acpi_object *object;u32 offset,length;
    assert(handle==(void*)1&&!strcmp(name,"_ROM"));assert(input->count==2);
    assert(input->pointer[0].type==ACPI_TYPE_INTEGER&&input->pointer[1].type==ACPI_TYPE_INTEGER);
    offset=input->pointer[0].integer.value;length=input->pointer[1].integer.value;
    assert(length<=4096&&offset+length<=sizeof(image));acpi_calls++;
    object=malloc(sizeof(*object)+length);assert(object);acpi_live++;
    object->type=acpi_mode==2?ACPI_TYPE_INTEGER:ACPI_TYPE_BUFFER;
    object->buffer.length=acpi_mode==3&&length?length-1:length;
    object->buffer.pointer=(unsigned char*)(object+1);memcpy(object->buffer.pointer,image+offset,length);
    output->pointer=object;
    if(acpi_mode==4){free(object);acpi_live--;output->pointer=NULL;}
    if(acpi_mode==5)mock_pci->removed=true;
    return acpi_mode==7?1:0;
}
static void acpi_free(void *pointer){if(pointer){assert(acpi_live);acpi_live--;free(pointer);}}
#define kfree acpi_free
void fixture_acpi_mode(unsigned mode){assert(!acpi_live);acpi_mode=mode;acpi_calls=0;}
unsigned fixture_acpi_calls(void){return acpi_calls;}
unsigned fixture_acpi_live(void){return acpi_live;}
#endif
