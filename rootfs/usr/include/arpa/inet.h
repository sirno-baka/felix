#ifndef FELIX_ARPA_INET_H
#define FELIX_ARPA_INET_H
#include <netinet/in.h>
#define INET_ADDRSTRLEN 16
#define INET6_ADDRSTRLEN 46
int inet_pton(int,const char*,void*);
const char *inet_ntop(int,const void*,char*,socklen_t);
uint32_t inet_addr(const char*);
char *inet_ntoa(struct in_addr);
#endif
