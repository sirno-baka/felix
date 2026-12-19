#ifndef POPUGOS_RUNTIME_H
#define POPUGOS_RUNTIME_H

/* Public Popug OS spelling. The underlying symbol aliases preserve ABI
 * compatibility with Rust standard libraries built before the rename. */
#include <felix/runtime.h>

#define popugos_heap_stats felix_heap_stats
#define popugos_rt_syscall6 felix_rt_syscall6
#define popugos_rt_alloc felix_rt_alloc
#define popugos_rt_zeroed felix_rt_zeroed
#define popugos_rt_realloc felix_rt_realloc
#define popugos_rt_free felix_rt_free
#define popugos_rt_heap_stats felix_rt_heap_stats

#endif
