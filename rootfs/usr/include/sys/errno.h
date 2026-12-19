/* errno is not a global variable, because that would make using it
   non-reentrant.  Instead, its address is returned by the function
   __errno.  */

#ifndef _SYS_ERRNO_H_
#ifdef __cplusplus
extern "C" {
#endif
#define _SYS_ERRNO_H_

#include <sys/reent.h>

#ifdef _REENT_THREAD_LOCAL
#define errno (_tls_errno)
#else /* _REENT_THREAD_LOCAL */

#ifndef _REENT_ONLY
#define errno (*__errno())
extern int *__errno (void);
#endif

#endif /* _REENT_THREAD_LOCAL */

/* Please don't use these variables directly.
   Use strerror instead. */
extern __IMPORT const char * const _sys_errlist[];
extern __IMPORT int _sys_nerr;
#ifdef __CYGWIN__
extern __IMPORT const char * const sys_errlist[];
extern __IMPORT int sys_nerr;
extern __IMPORT char *program_invocation_name;
extern __IMPORT char *program_invocation_short_name;
#endif

#define __errno_r(ptr) _REENT_ERRNO(ptr)

#define	EPERM 1		/* Not owner */
#define	ENOENT 2	/* No such file or directory */
#define	ESRCH 3		/* No such process */
#define	EINTR 4		/* Interrupted system call */
#define	EIO 5		/* I/O error */
#define	ENXIO 6		/* No such device or address */
#define	E2BIG 7		/* Arg list too long */
#define	ENOEXEC 8	/* Exec format error */
#define	EBADF 9		/* Bad file number */
#define	ECHILD 10	/* No children */
#define	EAGAIN 11	/* No more processes */
#define	ENOMEM 12	/* Not enough space */
#define	EACCES 13	/* Permission denied */
#define	EFAULT 14	/* Bad address */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define	ENOTBLK 15	/* Block device required */
#endif
#define	EBUSY 16	/* Device or resource busy */
#define	EEXIST 17	/* File exists */
#define	EXDEV 18	/* Cross-device link */
#define	ENODEV 19	/* No such device */
#define	ENOTDIR 20	/* Not a directory */
#define	EISDIR 21	/* Is a directory */
#define	EINVAL 22	/* Invalid argument */
#define	ENFILE 23	/* Too many open files in system */
#define	EMFILE 24	/* File descriptor value too large */
#define	ENOTTY 25	/* Not a character device */
#define	ETXTBSY 26	/* Text file busy */
#define	EFBIG 27	/* File too large */
#define	ENOSPC 28	/* No space left on device */
#define	ESPIPE 29	/* Illegal seek */
#define	EROFS 30	/* Read-only file system */
#define	EMLINK 31	/* Too many links */
#define	EPIPE 32	/* Broken pipe */
#define	EDOM 33		/* Mathematics argument out of domain of function */
#define	ERANGE 34	/* Result too large */
#define	ENOMSG 42	/* No message of desired type */
#define	EIDRM 43	/* Identifier removed */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define	ECHRNG 44	/* Channel number out of range */
#define	EL2NSYNC 45	/* Level 2 not synchronized */
#define	EL3HLT 46	/* Level 3 halted */
#define	EL3RST 47	/* Level 3 reset */
#define	ELNRNG 48	/* Link number out of range */
#define	EUNATCH 49	/* Protocol driver not attached */
#define	ENOCSI 50	/* No CSI structure available */
#define	EL2HLT 51	/* Level 2 halted */
#endif
#define	EDEADLK 35	/* Deadlock */
#define	ENOLCK 37	/* No lock */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define EBADE 52	/* Invalid exchange */
#define EBADR 53	/* Invalid request descriptor */
#define EXFULL 54	/* Exchange full */
#define ENOANO 55	/* No anode */
#define EBADRQC 56	/* Invalid request code */
#define EBADSLT 57	/* Invalid slot */
#define EDEADLOCK 200	/* File locking deadlock error */
#define EBFONT 59	/* Bad font file fmt */
#endif
#define ENOSTR 60	/* Not a stream */
#define ENODATA 61	/* No data (for no delay io) */
#define ETIME 62	/* Stream ioctl timeout */
#define ENOSR 63	/* No stream resources */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ENONET 64	/* Machine is not on the network */
#define ENOPKG 65	/* Package not installed */
#define EREMOTE 66	/* The object is remote */
#endif
#define ENOLINK 67	/* Virtual circuit is gone */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define EADV 68		/* Advertise error */
#define ESRMNT 69	/* Srmount error */
#define	ECOMM 70	/* Communication error on send */
#endif
#define EPROTO 71	/* Protocol error */
#define	EMULTIHOP 72	/* Multihop attempted */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define	ELBIN 202	/* Inode is remote (not really error) */
#define	EDOTDOT 73	/* Cross mount point (not really error) */
#endif
#define EBADMSG 74	/* Bad message */
#define EFTYPE 201	/* Inappropriate file type or format */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ENOTUNIQ 76	/* Given log. name not unique */
#define EBADFD 77	/* f.d. invalid for this operation */
#define EREMCHG 78	/* Remote address changed */
#define ELIBACC 79	/* Can't access a needed shared lib */
#define ELIBBAD 80	/* Accessing a corrupted shared lib */
#define ELIBSCN 81	/* .lib section in a.out corrupted */
#define ELIBMAX 82	/* Attempting to link in too many libs */
#define ELIBEXEC 83	/* Attempting to exec a shared library */
#endif
#define ENOSYS 38	/* Function not implemented */
#ifdef __CYGWIN__
#define ENMFILE 203      /* No more files */
#endif
#define ENOTEMPTY 39	/* Directory not empty */
#define ENAMETOOLONG 36	/* File or path name too long */
#define ELOOP 40	/* Too many symbolic links */
#define EOPNOTSUPP 95	/* Operation not supported on socket */
#define EPFNOSUPPORT 96 /* Protocol family not supported */
#define ECONNRESET 104  /* Connection reset by peer */
#define ENOBUFS 105	/* No buffer space available */
#define EAFNOSUPPORT 97 /* Address family not supported by protocol family */
#define EPROTOTYPE 91	/* Protocol wrong type for socket */
#define ENOTSOCK 88	/* Socket operation on non-socket */
#define ENOPROTOOPT 92	/* Protocol not available */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ESHUTDOWN 108	/* Can't send after socket shutdown */
#endif
#define ECONNREFUSED 111	/* Connection refused */
#define EADDRINUSE 98		/* Address already in use */
#define ECONNABORTED 103	/* Software caused connection abort */
#define ENETUNREACH 101		/* Network is unreachable */
#define ENETDOWN 100		/* Network interface is not configured */
#define ETIMEDOUT 110		/* Connection timed out */
#define EHOSTDOWN 112		/* Host is down */
#define EHOSTUNREACH 113	/* Host is unreachable */
#define EINPROGRESS 115		/* Connection already in progress */
#define EALREADY 114		/* Socket already connected */
#define EDESTADDRREQ 89	/* Destination address required */
#define EMSGSIZE 90		/* Message too long */
#define EPROTONOSUPPORT 93	/* Unknown protocol */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ESOCKTNOSUPPORT 94	/* Socket type not supported */
#endif
#define EADDRNOTAVAIL 99	/* Address not available */
#define ENETRESET 102		/* Connection aborted by network */
#define EISCONN 106		/* Socket is already connected */
#define ENOTCONN 107		/* Socket is not connected */
#define ETOOMANYREFS 109
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define EPROCLIM 205
#define EUSERS 87
#endif
#define EDQUOT 122
#define ESTALE 116
#define ENOTSUP 204		/* Not supported */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ENOMEDIUM 123   /* No medium (in tape drive) */
#endif
#if defined(__CYGWIN__) && !defined(__INSIDE_CYGWIN__)
#define ENOSHARE (_Pragma("GCC warning \"'ENOSHARE' is no longer used by Cygwin\"") 136)
#define ECASECLASH (_Pragma("GCC warning \"'ECASECLASH' is no longer used by Cygwin\"") 137)
#endif
#define EILSEQ 84		/* Illegal byte sequence */
#define EOVERFLOW 75	/* Value too large for defined data type */
#define ECANCELED 125	/* Operation canceled */
#define ENOTRECOVERABLE 131	/* State not recoverable */
#define EOWNERDEAD 130	/* Previous owner died */
#ifdef __LINUX_ERRNO_EXTENSIONS__
#define ESTRPIPE 86	/* Streams pipe error */
#endif
#define EWOULDBLOCK EAGAIN	/* Operation would block */

#define __ELASTERROR 2000	/* Users can add values starting here */

#ifdef __cplusplus
}
#endif
#endif /* _SYS_ERRNO_H */
