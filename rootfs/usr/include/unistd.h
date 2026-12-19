#ifndef _UNISTD_H_
#define _UNISTD_H_

# include <sys/unistd.h>

/* Popug OS runtime extensions not declared by the Newlib headers. */
int execv (const char *__path, char * const __argv[]);
int execvp (const char *__file, char * const __argv[]);

#endif /* _UNISTD_H_ */
