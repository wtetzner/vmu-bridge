#ifndef VMU_TARGET_H
#define VMU_TARGET_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

enum {
    TARGET_FILE_MAX = 254 * 512,
    TARGET_LIST_ENTRY_SIZE = 15
};

enum target_presence {
    TARGET_NO_CONTROLLER,
    TARGET_NO_VMU,
    TARGET_READY
};

struct target_info {
    enum target_presence presence;
    char game[13];
    char title[17];
    bool readable;
};

/* Initialize after KOS has brought up Maple, before starting worker threads. */
void target_init(void);
/* Changes on controller/VMU attachment, detachment, and install attempts. */
unsigned target_generation(unsigned port, unsigned slot);
/* Bit 0 is A1, bit 1 is A2, and so on through D2. Reads Maple state only. */
uint8_t target_slot_mask(void);
void target_scan(unsigned port, unsigned slot, struct target_info *out);
/* Empty names select the installed game. Output filenames are raw directory bytes. */
bool target_read_file(unsigned port, unsigned slot, unsigned expected_generation, const char *name,
                      uint8_t image[TARGET_FILE_MAX], size_t *size, uint8_t filename[12],
                      char *message, size_t message_size);
/* Entries are type, 12 filename bytes, and a big-endian block count. */
bool target_list_files(unsigned port, unsigned slot, unsigned expected_generation,
                       uint8_t *out, size_t capacity, size_t *size,
                       char *message, size_t message_size);
bool target_install(unsigned port, unsigned slot, unsigned expected_generation, const char *name,
                    const uint8_t *image, size_t size, bool replace, bool data,
                    char *message, size_t message_size);

#endif
