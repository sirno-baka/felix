#include <stdio.h>

/* 64-bit arithmetic: pulls __muldi3/__udivdi3 from libgcc,
   %lld/%llu formatting from newlib. */
int main(void) {
    long long a = 123456789LL, b = 987654321LL;
    unsigned long long u = 1ULL << 40;
    printf("mul=%lld\n", a * b);
    printf("udiv=%llu\n", u / 3ULL);
    return 0;
}