#ifndef FELIX_RUNTIME_H
#define FELIX_RUNTIME_H
/* Shared i386 runtime ABI v1. Raw syscalls return negative kernel errors;
 * libc wrappers translate them into the shared per-thread errno. */
typedef __SIZE_TYPE__ fr_size;
typedef __UINTPTR_TYPE__ fr_addr;
struct felix_heap_stats {
    fr_size mapped_bytes, live_allocations, map_calls, unmap_calls;
};
#ifdef __cplusplus
extern "C" {
#endif
int felix_rt_syscall6(unsigned n, unsigned a, unsigned b, unsigned c,
                      unsigned d, unsigned e, unsigned f);
void *felix_rt_alloc(fr_size size, fr_size align);
void *felix_rt_zeroed(fr_size size, fr_size align);
void *felix_rt_realloc(void *ptr, fr_size size, fr_size align);
void felix_rt_free(void *ptr);
void felix_rt_heap_stats(struct felix_heap_stats *out);
/* ISO C allocation entry points share exactly the same allocator state. */
void *malloc(fr_size size);
void *calloc(fr_size count, fr_size size);
void *realloc(void *ptr, fr_size size);
void free(void *ptr);
void *aligned_alloc(fr_size align, fr_size size);
#ifdef __cplusplus
}
#endif
#endif
