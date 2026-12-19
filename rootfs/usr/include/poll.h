#ifndef FELIX_POLL_H
#define FELIX_POLL_H
#include <sys/types.h>
typedef unsigned long nfds_t;
struct pollfd { int fd; short events,revents; };
#define POLLIN 1
#define POLLPRI 2
#define POLLOUT 4
#define POLLERR 8
#define POLLHUP 16
#define POLLNVAL 32
int poll(struct pollfd *,nfds_t,int);
#endif
