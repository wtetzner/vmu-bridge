#include "vmu_target.h"

#include <arch/irq.h>
#include <dc/maple.h>
#include <dc/maple/vmu.h>
#include <dc/vmufs.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

enum {
    SLOT_COUNT = 2,
    ROOT_BLOCK = 255,
    GAME_MAX_BLOCKS = 128,
    ENTRIES_PER_BLOCK = VMU_BLOCK_SIZE / sizeof(vmu_dir_t)
};

_Static_assert(TARGET_FILE_MAX == (ROOT_BLOCK - 1) * VMU_BLOCK_SIZE, "File must fit the user area");
_Static_assert(TARGET_LIST_ENTRY_SIZE == 1 + VMU_FILENAME_SIZE + 2, "Directory entry wire width");

struct mounted_vmu {
    unsigned port;
    unsigned slot;
    unsigned generation;
    maple_device_t *device;
};

struct filesystem {
    vmu_root_t root;
    vmu_dir_t *directory;
    uint16_t fat[ROOT_BLOCK + 1];
};

static volatile unsigned generations[MAPLE_PORT_COUNT][SLOT_COUNT];

static void target_changed(maple_device_t *device, void *user_data) {
    (void)user_data;
    if(device->unit == 0) {
        for(unsigned slot = 0; slot < SLOT_COUNT; ++slot)
            ++generations[device->port][slot];
    } else if(device->unit <= SLOT_COUNT) {
        ++generations[device->port][device->unit - 1];
    }
}

void target_init(void) {
    irq_mask_t irq = arch_irq_disable();
    maple_attach_callback(MAPLE_FUNC_CONTROLLER | MAPLE_FUNC_MEMCARD, target_changed, NULL);
    maple_detach_callback(MAPLE_FUNC_CONTROLLER | MAPLE_FUNC_MEMCARD, target_changed, NULL);
    arch_irq_restore(irq);
}

unsigned target_generation(unsigned port, unsigned slot) {
    if(port >= MAPLE_PORT_COUNT || slot < 1 || slot > SLOT_COUNT)
        return 0;
    return generations[port][slot - 1];
}

static enum target_presence get_target(unsigned port, unsigned slot,
                                       struct mounted_vmu *target) {
    if(port >= MAPLE_PORT_COUNT || slot < 1 || slot > SLOT_COUNT)
        return TARGET_NO_CONTROLLER;

    irq_mask_t irq = arch_irq_disable();
    maple_device_t *controller = maple_enum_dev(port, 0);
    maple_device_t *device = maple_enum_dev(port, slot);
    enum target_presence presence = TARGET_NO_CONTROLLER;
    if(controller && (controller->info.functions & MAPLE_FUNC_CONTROLLER)) {
        presence = TARGET_NO_VMU;
        const uint32_t required = MAPLE_FUNC_MEMCARD | MAPLE_FUNC_LCD | MAPLE_FUNC_CLOCK;
        if(device && (device->info.functions & required) == required) {
            *target = (struct mounted_vmu){port, slot, target_generation(port, slot), device};
            presence = TARGET_READY;
        }
    }
    arch_irq_restore(irq);
    return presence;
}

uint8_t target_slot_mask(void) {
    irq_mask_t irq = arch_irq_disable();
    uint8_t mask = 0;
    for(unsigned port = 0; port < MAPLE_PORT_COUNT; ++port) {
        for(unsigned slot = 1; slot <= SLOT_COUNT; ++slot) {
            struct mounted_vmu target;
            if(get_target(port, slot, &target) == TARGET_READY)
                mask |= 1u << (port * SLOT_COUNT + slot - 1);
        }
    }
    arch_irq_restore(irq);
    return mask;
}

static bool still_mounted(const struct mounted_vmu *target) {
    struct mounted_vmu current;
    return get_target(target->port, target->slot, &current) == TARGET_READY &&
           current.generation == target->generation && current.device == target->device;
}

static bool read_block(const struct mounted_vmu *target, unsigned block, void *data) {
    return still_mounted(target) && vmu_block_read(target->device, block, data) == MAPLE_EOK &&
           still_mounted(target);
}

static bool write_verified(const struct mounted_vmu *target, unsigned block, const void *data) {
    if(!still_mounted(target) || vmu_block_write(target->device, block, data) != MAPLE_EOK)
        return false;

    uint8_t check[VMU_BLOCK_SIZE];
    /* A short read must not accidentally compare equal to the expected block. */
    for(size_t i = 0; i < sizeof(check); ++i)
        check[i] = (uint8_t)~((const uint8_t *)data)[i];
    return read_block(target, block, check) && memcmp(check, data, sizeof(check)) == 0;
}

static const char *read_directory(const struct mounted_vmu *target, struct filesystem *fs) {
    if(!read_block(target, ROOT_BLOCK, &fs->root))
        return "Could not read the VMU root block.";

    const vmu_root_t *root = &fs->root;
    for(size_t i = 0; i < sizeof(root->magic); ++i) {
        if(root->magic[i] != 0x55)
            return "VMU is unformatted or has an invalid root block.";
    }

    /* The directory descends from dir_loc. All metadata must be out of the user
       area, and the directory, FAT and root blocks must be disjoint. */
    if(root->blk_cnt < 2 || root->blk_cnt >= ROOT_BLOCK ||
       root->fat_size != 1 || root->fat_loc < root->blk_cnt || root->fat_loc >= ROOT_BLOCK ||
       root->dir_size == 0 || root->dir_loc >= ROOT_BLOCK || root->dir_loc < root->blk_cnt ||
       root->dir_size > root->dir_loc - root->blk_cnt + 1)
        return "Unsupported or invalid VMU filesystem layout.";

    unsigned dir_first = root->dir_loc + 1 - root->dir_size;
    if(root->fat_loc >= dir_first && root->fat_loc <= root->dir_loc)
        return "VMU directory overlaps the FAT.";

    fs->directory = calloc(root->dir_size, VMU_BLOCK_SIZE);
    if(!fs->directory)
        return "Out of memory reading the VMU directory.";

    for(unsigned i = 0; i < root->dir_size; ++i) {
        if(!read_block(target, root->dir_loc - i, fs->directory + i * ENTRIES_PER_BLOCK))
            return "Could not read the VMU directory.";
    }
    return NULL;
}

static void display_text(char *out, const void *source, size_t width) {
    const uint8_t *bytes = source;
    size_t end = 0;
    while(end < width && bytes[end]) {
        out[end] = bytes[end] >= 0x20 && bytes[end] <= 0x7e ? (char)bytes[end] : '?';
        ++end;
    }
    while(end && out[end - 1] == ' ')
        --end;
    out[end] = '\0';
}

void target_scan(unsigned port, unsigned slot, struct target_info *out) {
    struct mounted_vmu target;
    *out = (struct target_info){.presence = get_target(port, slot, &target)};
    if(out->presence != TARGET_READY || vmufs_mutex_lock() != 0)
        return;

    struct filesystem fs = {0};
    if(!read_directory(&target, &fs)) {
        unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
        for(unsigned i = 0; i < entries; ++i) {
            const vmu_dir_t *entry = &fs.directory[i];
            if(entry->filetype != VMU_FILE_GAME)
                continue;
            display_text(out->game, entry->filename, sizeof(entry->filename));
            uint8_t header[VMU_BLOCK_SIZE] = {0};
            /* Standalone games begin at block zero. Their VMS header is the next block. */
            if(entry->firstblk == 0 && entry->filesize >= 2 && read_block(&target, 1, header))
                display_text(out->title, header, sizeof(out->title) - 1);
            break;
        }
        out->readable = still_mounted(&target);
    }
    free(fs.directory);
    vmufs_mutex_unlock();

    if(!out->readable && !still_mounted(&target))
        *out = (struct target_info){.presence = get_target(port, slot, &target)};
}

/* Validate every live chain before treating any block as safe to overwrite.
   An allocated block without a directory owner is still unavailable. */
static bool collect_owners(const struct filesystem *fs, int *owner) {
    for(unsigned block = 0; block < fs->root.blk_cnt; ++block)
        owner[block] = -1;

    unsigned entries = fs->root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        const vmu_dir_t *entry = &fs->directory[i];
        if(!entry->filetype)
            continue;
        if(entry->filesize == 0 || entry->filesize > fs->root.blk_cnt)
            return false;
        unsigned block = entry->firstblk;
        for(unsigned j = 0; j < entry->filesize; ++j) {
            if(block >= fs->root.blk_cnt || owner[block] != -1)
                return false;
            owner[block] = i;
            block = fs->fat[block];
        }
        if(block != VMU_FAT_LAST_IN_FILE)
            return false;
    }
    return true;
}

/* The caller holds the VMU filesystem mutex. The captured generation ensures
   the card cannot be exchanged between selecting a slot and opening it. */
static const char *load_filesystem(unsigned port, unsigned slot, unsigned expected_generation,
                                  struct mounted_vmu *target, struct filesystem *fs, int *owner) {
    enum target_presence presence = get_target(port, slot, target);
    if(presence == TARGET_NO_CONTROLLER)
        return "No controller on that port.";
    if(presence == TARGET_NO_VMU)
        return "No VMU in that slot.";
    if(target->generation != expected_generation)
        return "The VMU changed during the request. Retry with the current card.";

    const char *error = read_directory(target, fs);
    if(error)
        return error;
    if(!read_block(target, fs->root.fat_loc, fs->fat))
        return "Could not read the VMU FAT.";
    if(!collect_owners(fs, owner))
        return "VMU has an inconsistent FAT or directory.";
    return NULL;
}

static bool is_vms_file(const vmu_dir_t *entry) {
    return entry->filetype == VMU_FILE_GAME || entry->filetype == VMU_FILE_DATA;
}

static void directory_name(const vmu_dir_t *entry, char name[VMU_FILENAME_SIZE + 1]) {
    memcpy(name, entry->filename, VMU_FILENAME_SIZE);
    name[VMU_FILENAME_SIZE] = '\0';
    size_t length = strlen(name);
    while(length && name[length - 1] == ' ')
        name[--length] = '\0';
}

static bool finish_read(const struct mounted_vmu *target, struct filesystem *fs,
                        const char *error, char *message, size_t message_size) {
    free(fs->directory);
    if(target->device && !still_mounted(target))
        error = "VMU disconnected during the read.";
    vmufs_mutex_unlock();
    if(error) {
        snprintf(message, message_size, "%s", error);
        return false;
    }
    snprintf(message, message_size, "%c%u: VMU read complete.", 'A' + target->port, target->slot);
    return true;
}

bool target_list_files(unsigned port, unsigned slot, unsigned expected_generation,
                       uint8_t *out, size_t capacity, size_t *size,
                       char *message, size_t message_size) {
    *size = 0;
    if(vmufs_mutex_lock() != 0) {
        snprintf(message, message_size, "VMU filesystem is busy.");
        return false;
    }

    struct mounted_vmu target = {0};
    struct filesystem fs = {0};
    int owner[ROOT_BLOCK + 1];
    const char *error = load_filesystem(port, slot, expected_generation, &target, &fs, owner);
    if(error)
        return finish_read(&target, &fs, error, message, message_size);

    size_t written = 0;
    unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        const vmu_dir_t *entry = &fs.directory[i];
        if(!is_vms_file(entry))
            continue;
        if(capacity - written < TARGET_LIST_ENTRY_SIZE)
            return finish_read(&target, &fs, "VMU directory is too large.", message, message_size);

        uint8_t *wire = out + written;
        wire[0] = entry->filetype;
        memcpy(wire + 1, entry->filename, VMU_FILENAME_SIZE);
        wire[1 + VMU_FILENAME_SIZE] = entry->filesize >> 8;
        wire[2 + VMU_FILENAME_SIZE] = entry->filesize & 0xff;
        written += TARGET_LIST_ENTRY_SIZE;
    }

    if(!finish_read(&target, &fs, NULL, message, message_size))
        return false;
    *size = written;
    return true;
}

bool target_read_file(unsigned port, unsigned slot, unsigned expected_generation, const char *name,
                      uint8_t image[TARGET_FILE_MAX], size_t *size, uint8_t filename[12],
                      char *message, size_t message_size) {
    *size = 0;
    if(vmufs_mutex_lock() != 0) {
        snprintf(message, message_size, "VMU filesystem is busy.");
        return false;
    }

    struct mounted_vmu target = {0};
    struct filesystem fs = {0};
    int owner[ROOT_BLOCK + 1];
    const char *error = load_filesystem(port, slot, expected_generation, &target, &fs, owner);
    if(error)
        return finish_read(&target, &fs, error, message, message_size);

    const vmu_dir_t *match = NULL;
    unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        const vmu_dir_t *entry = &fs.directory[i];
        if(!is_vms_file(entry))
            continue;
        char candidate[VMU_FILENAME_SIZE + 1];
        directory_name(entry, candidate);
        if(*name ? strcmp(name, candidate) != 0 : entry->filetype != VMU_FILE_GAME)
            continue;
        if(match)
            return finish_read(&target, &fs, "The VMU has multiple matching files.", message, message_size);
        match = entry;
    }
    if(!match) {
        error = *name ? "File not found on the VMU." : "No game is installed on the VMU.";
        return finish_read(&target, &fs, error, message, message_size);
    }

    size_t length = (size_t)match->filesize * VMU_BLOCK_SIZE;
    memset(image, 0, length);
    unsigned block = match->firstblk;
    /* load_filesystem validated the complete chain, including its terminator. */
    for(size_t offset = 0; offset < length; offset += VMU_BLOCK_SIZE) {
        if(!read_block(&target, block, image + offset))
            return finish_read(&target, &fs, "Could not read a VMU file block.", message, message_size);
        block = fs.fat[block];
    }
    memcpy(filename, match->filename, VMU_FILENAME_SIZE);

    if(!finish_read(&target, &fs, NULL, message, message_size))
        return false;
    *size = length;
    return true;
}

static bool valid_filename(const char *name) {
    size_t length = strlen(name);
    if(!length || length > VMU_FILENAME_SIZE || name[length - 1] == ' ' ||
       !strcmp(name, ".") || !strcmp(name, ".."))
        return false;
    return strspn(name, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.- ") == length;
}

bool target_install(unsigned port, unsigned slot, unsigned expected_generation, const char *name,
                    const uint8_t *image, size_t size, bool replace, bool data,
                    char *message, size_t message_size) {
    size_t minimum = data ? VMU_BLOCK_SIZE : 2 * VMU_BLOCK_SIZE;
    size_t maximum = data ? TARGET_FILE_MAX : GAME_MAX_BLOCKS * VMU_BLOCK_SIZE;
    if(!valid_filename(name) || size % VMU_BLOCK_SIZE || size < minimum || size > maximum) {
        snprintf(message, message_size, "Invalid VMU filename or VMS length.");
        return false;
    }

    if(vmufs_mutex_lock() != 0) {
        snprintf(message, message_size, "VMU filesystem is busy.");
        return false;
    }

    struct mounted_vmu target = {0};
    struct filesystem fs = {0};
    int owner[ROOT_BLOCK + 1];
    bool write_started = false;
    const char *error = load_filesystem(port, slot, expected_generation, &target, &fs, owner);
    if(error)
        goto done;

    int existing = -1, empty = -1;
    unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        const vmu_dir_t *entry = &fs.directory[i];
        if(!entry->filetype) {
            if(empty < 0)
                empty = i;
            continue;
        }

        char candidate[VMU_FILENAME_SIZE + 1];
        directory_name(entry, candidate);
        bool matching_name = strcasecmp(candidate, name) == 0;
        bool replaceable = data ? entry->filetype == VMU_FILE_DATA && !strcmp(candidate, name)
                                : entry->filetype == VMU_FILE_GAME;
        if(replaceable) {
            if(existing >= 0) {
                error = "VMU contains multiple matching entries.";
                goto done;
            }
            existing = i;
        } else if(matching_name) {
            error = "Another VMU file already uses that name.";
            goto done;
        }
    }
    if(existing >= 0 && !replace) {
        error = data ? "VMU already has that data file. Use --replace to overwrite it."
                     : "VMU already has a game. Use --replace to overwrite it.";
        goto done;
    }

    int index = existing >= 0 ? existing : empty;
    if(index < 0) {
        error = "VMU directory is full.";
        goto done;
    }

    unsigned blocks = size / VMU_BLOCK_SIZE;
    if(blocks > fs.root.blk_cnt) {
        error = "File exceeds the VMU user area.";
        goto done;
    }

    uint16_t chain[ROOT_BLOCK + 1];
    bool retire_old_data = false;
    if(data) {
        /* Allocate saves from the high end, and keep an existing file intact
           during the payload write if there is space for a fresh chain. */
        unsigned found = 0;
        for(unsigned block = fs.root.blk_cnt; block-- && found < blocks;) {
            if(fs.fat[block] == VMU_FAT_UNALLOCATED)
                chain[found++] = block;
        }
        retire_old_data = existing >= 0 && found == blocks;
        if(existing >= 0) {
            for(unsigned block = fs.root.blk_cnt; block-- && found < blocks;) {
                if(owner[block] == existing)
                    chain[found++] = block;
            }
        }
        if(found != blocks) {
            error = "VMU does not have enough free space for the data file.";
            goto done;
        }
    } else {
        /* Games need block zero and consecutive blocks. */
        for(unsigned block = 0; block < blocks; ++block) {
            bool reclaimable = existing >= 0 && owner[block] == existing;
            if(!reclaimable && fs.fat[block] != VMU_FAT_UNALLOCATED) {
                error = "VMU needs contiguous free space from block 0. Back up and move data files.";
                goto done;
            }
            chain[block] = block;
        }
    }

    /* Reclaim only the old file's validated chain. Preserve every other FAT
       entry and keep a replacement in its existing directory slot. */
    uint16_t old_fat[ROOT_BLOCK + 1];
    memcpy(old_fat, fs.fat, sizeof(old_fat));
    if(existing >= 0 && !retire_old_data) {
        for(unsigned block = 0; block < fs.root.blk_cnt; ++block) {
            if(owner[block] == existing)
                fs.fat[block] = VMU_FAT_UNALLOCATED;
        }
    }
    for(unsigned i = 0; i < blocks; ++i)
        fs.fat[chain[i]] = i + 1 < blocks ? chain[i + 1] : VMU_FAT_LAST_IN_FILE;

    vmu_dir_t *entry = &fs.directory[index];
    memset(entry, 0, sizeof(*entry));
    entry->filetype = data ? VMU_FILE_DATA : VMU_FILE_GAME;
    memcpy(entry->filename, name, strlen(name));
    entry->firstblk = chain[0];
    entry->filesize = blocks;
    entry->hdroff = data ? 0 : 1;
    vmufs_dir_fill_time(entry);

    /* Verify all payload blocks before publishing metadata. Replacing a file
       can overwrite some of its existing blocks before metadata is committed. */
    for(unsigned remaining = blocks; remaining; --remaining) {
        unsigned i = remaining - 1;
        write_started = true;
        if(!write_verified(&target, chain[i], image + i * VMU_BLOCK_SIZE)) {
            error = "File block write or verification failed. Check the VMU before ejecting.";
            goto done;
        }
    }
    if(memcmp(old_fat, fs.fat, sizeof(old_fat)) &&
       !write_verified(&target, fs.root.fat_loc, fs.fat)) {
        error = "VMU FAT write or verification failed. Check the VMU before ejecting.";
        goto done;
    }
    unsigned dir_group = index / ENTRIES_PER_BLOCK;
    if(!write_verified(&target, fs.root.dir_loc - dir_group,
                       fs.directory + dir_group * ENTRIES_PER_BLOCK)) {
        error = "VMU directory write or verification failed. Check the VMU before ejecting.";
        goto done;
    }

    if(retire_old_data) {
        /* The directory now points at the verified replacement. Free the old
           chain only after that entry has been published. */
        for(unsigned block = 0; block < fs.root.blk_cnt; ++block) {
            if(owner[block] == existing)
                fs.fat[block] = VMU_FAT_UNALLOCATED;
        }
        if(!write_verified(&target, fs.root.fat_loc, fs.fat)) {
            error = "Data file installed, but cleanup of its old FAT chain failed.";
            goto done;
        }
    }

done:
    free(fs.directory);
    if(target.device && !still_mounted(&target))
        error = write_started ? "VMU disconnected during the write. Check the card before use."
                              : "VMU disconnected before the write.";
    if(write_started) {
        irq_mask_t irq = arch_irq_disable();
        ++generations[port][slot - 1];
        arch_irq_restore(irq);
    }
    vmufs_mutex_unlock();

    if(error) {
        snprintf(message, message_size, "%c%u: %s", 'A' + port, slot, error);
        return false;
    }
    snprintf(message, message_size, "%c%u: installed %s (%u blocks).",
             'A' + port, slot, name, (unsigned)(size / VMU_BLOCK_SIZE));
    return true;
}
