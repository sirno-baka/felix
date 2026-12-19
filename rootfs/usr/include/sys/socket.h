#ifndef FELIX_SOCKET_H
#define FELIX_SOCKET_H
#include <sys/types.h>
#include <stdint.h>
typedef uint32_t socklen_t;
typedef uint16_t sa_family_t;
struct sockaddr { sa_family_t sa_family; char sa_data[14]; };
struct sockaddr_storage { sa_family_t ss_family; unsigned char __pad[126]; };
#define AF_UNSPEC 0
#define AF_UNIX 1
#define AF_INET 2
#define AF_INET6 10
#define PF_INET AF_INET
#define PF_INET6 AF_INET6
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOCK_NONBLOCK 0x800
#define SOCK_CLOEXEC 0x80000
#define SOL_SOCKET 1
#define SO_REUSEADDR 2
#define SO_TYPE 3
#define SO_ERROR 4
#define SO_KEEPALIVE 9
#define SHUT_RD 0
#define SHUT_WR 1
#define SHUT_RDWR 2
#define MSG_PEEK 2
#define MSG_DONTWAIT 0x40
#define MSG_NOSIGNAL 0x4000
int socket(int,int,int);
int bind(int,const struct sockaddr*,socklen_t);
int connect(int,const struct sockaddr*,socklen_t);
int listen(int,int);
int accept(int,struct sockaddr*,socklen_t*);
int accept4(int,struct sockaddr*,socklen_t*,int);
int getsockname(int,struct sockaddr*,socklen_t*);
int getpeername(int,struct sockaddr*,socklen_t*);
ssize_t send(int,const void*,size_t,int);
ssize_t recv(int,void*,size_t,int);
ssize_t sendto(int,const void*,size_t,int,const struct sockaddr*,socklen_t);
ssize_t recvfrom(int,void*,size_t,int,struct sockaddr*,socklen_t*);
int shutdown(int,int);
int getsockopt(int,int,int,void*,socklen_t*);
int setsockopt(int,int,int,const void*,socklen_t);
int socketpair(int,int,int,int[2]);
#endif
