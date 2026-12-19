#ifndef POPUGOS_SEMAPHORE_H
#define POPUGOS_SEMAPHORE_H
#include <stdint.h>
#include <time.h>
#include <limits.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef uint32_t sem_t;
#define SEM_FAILED ((sem_t *)0)
#define SEM_VALUE_MAX INT_MAX
int sem_init(sem_t *,int,unsigned);
int sem_destroy(sem_t *);
int sem_wait(sem_t *);
int sem_trywait(sem_t *);
int sem_timedwait(sem_t *,const struct timespec *);
int sem_post(sem_t *);
int sem_getvalue(sem_t *,int *);
#ifdef __cplusplus
}
#endif
#endif
