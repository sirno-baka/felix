#include <stdio.h>
#include <stdlib.h>

#define SIZE (1024 * 1024)

int main(void)
{
    FILE *f;
    unsigned long i;
    unsigned long errors = 0;
    int value;

    f = fopen("test.bin", "wb");
    if (!f) {
        perror("Open for write");
        return 1;
    }

    printf("Writing...\n");

    for (i = 0; i < SIZE; i++) {
        if (fputc(i & 0xFF, f) == EOF) {
            perror("Write error");
            fclose(f);
            return 1;
        }
    }

    if (fclose(f) != 0) {
        perror("Close error");
        return 1;
    }

    printf("Reading and verifying...\n");

    f = fopen("test.bin", "rb");
    if (!f) {
        perror("Open for read");
        return 1;
    }

    for (i = 0; i < SIZE; i++) {
        value = fgetc(f);

        if (value != (int)(i & 0xFF)) {
            errors++;

            if (errors <= 10)
                printf("Error at offset %lu\n", i);
        }
    }

    fclose(f);

    printf("Tested: %lu bytes\n", i);
    printf("Errors: %lu\n", errors);
    printf("Result: %s\n", errors ? "FAIL" : "PASS");

    return errors ? 1 : 0;
}