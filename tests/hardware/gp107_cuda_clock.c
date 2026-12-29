#include <cuda.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define CHECK(operation) do { \
    CUresult status = (operation); \
    if (status != CUDA_SUCCESS) { \
        const char *name = NULL; \
        cuGetErrorName(status, &name); \
        fprintf(stderr, "%s failed with %s (%d)\n", #operation, \
                name ? name : "unknown status", status); \
        return 1; \
    } \
} while (0)

/* Pascal sm_61 cycle counts against the GPU-wide nanosecond timer.
 * The independent iteration limit bounds the kernel if the timer stalls. */
static const char program[] =
    ".version 6.0\n"
    ".target sm_61\n"
    ".address_size 64\n"
    ".visible .entry measure_clock(.param .u64 destination) {\n"
    "  .reg .u64 addr, time_start, cycles_start, elapsed, cycles, answer;\n"
    "  .reg .u32 remaining, index;\n"
    "  .reg .pred done;\n"
    "  ld.param.u64 addr, [destination];\n"
    "  mov.u32 remaining, 8388608;\n"
    "  mov.u64 time_start, %globaltimer;\n"
    "  mov.u64 cycles_start, %clock64;\n"
    "sample:\n"
    "  mov.u64 elapsed, %globaltimer;\n"
    "  sub.u64 elapsed, elapsed, time_start;\n"
    "  setp.ge.u64 done, elapsed, 4000000;\n"
    "  @done bra finish;\n"
    "  sub.u32 remaining, remaining, 1;\n"
    "  setp.eq.u32 done, remaining, 0;\n"
    "  @!done bra sample;\n"
    "finish:\n"
    "  mov.u64 cycles, %clock64;\n"
    "  sub.u64 cycles, cycles, cycles_start;\n"
    "  mov.u32 index, %tid.x;\n"
    "  setp.ne.u32 done, index, 0;\n"
    "  @done ret;\n"
    "  mov.u32 index, %ctaid.x;\n"
    "  mad.wide.u32 addr, index, 24, addr;\n"
    "  mov.u64 answer, 42;\n"
    "  st.global.u64 [addr], cycles;\n"
    "  st.global.u64 [addr+8], elapsed;\n"
    "  st.global.u64 [addr+16], answer;\n"
    "  ret;\n"
    "}\n";

int main(int argc, char **argv)
{
    CUdevice device;
    CUcontext context;
    CUmodule module;
    CUfunction function;
    CUdeviceptr destination;
    int major, minor;
    char address[32];
    enum { LOAD_BLOCKS = 1024 };
    uint64_t sample[LOAD_BLOCKS][3];
    const int sustained = argc == 3 && strcmp(argv[2], "--sustained") == 0;
    const unsigned blocks = sustained ? LOAD_BLOCKS : 1;
    const size_t bytes = blocks * sizeof(sample[0]);

    if (argc != 2 && !sustained) {
        fprintf(stderr, "Usage: %s PCI_BUS_ID [--sustained]\n", argv[0]);
        return 1;
    }
    CHECK(cuInit(0));
    CHECK(cuDeviceGetByPCIBusId(&device, argv[1]));
    CHECK(cuDeviceGetPCIBusId(address, sizeof(address), device));
    CHECK(cuDeviceGetAttribute(&major, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR, device));
    CHECK(cuDeviceGetAttribute(&minor, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR, device));
    if (major != 6 || minor != 1) {
        fprintf(stderr, "Expected an sm_61 GPU at %s, found sm_%d%d\n", address, major, minor);
        return 1;
    }
    printf("CUDA device at %s\n", address);
    CHECK(cuDevicePrimaryCtxRetain(&context, device));
    CHECK(cuCtxSetCurrent(context));
    CHECK(cuModuleLoadData(&module, program));
    CHECK(cuModuleGetFunction(&function, module, "measure_clock"));
    CHECK(cuMemAlloc(&destination, bytes));
    void *args[] = { &destination };

    for (unsigned int index = 0; index < 5; index++) {
        uint64_t cycles = 0, ns = 0;
        for (unsigned round = 0; round < (sustained ? 25u : 1u); round++) {
            CHECK(cuMemsetD8(destination, 0, bytes));
            CHECK(cuLaunchKernel(function, blocks, 1, 1, sustained ? 128 : 1, 1, 1,
                                 0, NULL, args, NULL));
            CHECK(cuCtxSynchronize());
            CHECK(cuMemcpyDtoH(sample, destination, bytes));
            for (unsigned block = 0; block < blocks; block++) {
                if (!sample[block][0] || sample[block][1] < 4000000 || sample[block][2] != 42) {
                    fprintf(stderr, "Invalid GPU clock sample %u round %u block %u\n",
                            index + 1, round, block);
                    return 1;
                }
                cycles += sample[block][0];
                ns += sample[block][1];
            }
        }
        printf("GPU clock sample %u cycles=%" PRIu64 " ns=%" PRIu64 " MHz=%.3f\n",
               index + 1, cycles, ns, (double)cycles * 1000 / (double)ns);
    }

    CHECK(cuMemFree(destination));
    CHECK(cuModuleUnload(module));
    CHECK(cuCtxSetCurrent(NULL));
    CHECK(cuDevicePrimaryCtxRelease(device));
    puts("GPU returned 42 (expected 42)");
    return 0;
}
