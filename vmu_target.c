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

_Static_assert(TARGET_RESULT_SIZE == VMU_BLOCK_SIZE, "Result must occupy one VMU block");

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

bool target_read_results(unsigned port, unsigned slot, unsigned expected_generation,
                         uint8_t result[TARGET_RESULT_SIZE], char *message, size_t message_size) {
    if(vmufs_mutex_lock() != 0) {
        snprintf(message, message_size, "VMU filesystem is busy.");
        return false;
    }

    struct mounted_vmu target;
    struct filesystem fs = {0};
    const char *error = NULL;
    enum target_presence presence = get_target(port, slot, &target);
    if(presence != TARGET_READY) {
        error = presence == TARGET_NO_CONTROLLER ? "No controller on that port." : "No VMU in that slot.";
        goto done;
    }
    if(target.generation != expected_generation) {
        error = "VMU changed during the result request.";
        goto done;
    }

    error = read_directory(&target, &fs);
    if(error)
        goto done;
    if(!read_block(&target, fs.root.fat_loc, fs.fat)) {
        error = "Could not read the VMU FAT.";
        goto done;
    }

    int owner[ROOT_BLOCK + 1];
    if(!collect_owners(&fs, owner)) {
        error = "VMU has an inconsistent FAT or directory.";
        goto done;
    }

    int game = -1;
    unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        if(fs.directory[i].filetype != VMU_FILE_GAME)
            continue;
        if(game >= 0) {
            error = "VMU contains multiple game entries.";
            goto done;
        }
        game = i;
    }
    if(game < 0) {
        error = "No experiment game is installed.";
        goto done;
    }

    const vmu_dir_t *entry = &fs.directory[game];
    unsigned blocks = entry->filesize;
    if(entry->firstblk != 0 || blocks < 3 || blocks > GAME_MAX_BLOCKS) {
        error = "Installed game has no supported result block.";
        goto done;
    }
    for(unsigned block = 0; block + 1 < blocks; ++block) {
        if(fs.fat[block] != block + 1) {
            error = "Installed game does not occupy contiguous blocks.";
            goto done;
        }
    }
    /* The validated game chain owns this final block. No FAT or file data is written. */
    memset(result, 0, TARGET_RESULT_SIZE);
    if(!read_block(&target, blocks - 1, result)) {
        error = "Could not read the experiment result block.";
        goto done;
    }
    if(memcmp(result, "VMUR", 4) || result[4] != TARGET_RESULT_VERSION)
        error = "Installed game has no supported result block.";

done:
    free(fs.directory);
    if(presence == TARGET_READY && !still_mounted(&target))
        error = "VMU disconnected during the result request.";
    vmufs_mutex_unlock();

    if(error) {
        snprintf(message, message_size, "%c%u: %s", 'A' + port, slot, error);
        return false;
    }
    snprintf(message, message_size, "%c%u: read experiment results.", 'A' + port, slot);
    return true;
}

static bool valid_filename(const char *name) {
    size_t length = strlen(name);
    if(!length || length > VMU_FILENAME_SIZE ||
       !strcmp(name, ".") || !strcmp(name, ".."))
        return false;
    return strspn(name, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_.-") == length;
}

static bool filename_matches(const vmu_dir_t *entry, const char *name) {
    char filename[VMU_FILENAME_SIZE + 1];
    memcpy(filename, entry->filename, VMU_FILENAME_SIZE);
    filename[VMU_FILENAME_SIZE] = '\0';
    size_t length = strlen(filename);
    while(length && filename[length - 1] == ' ')
        filename[--length] = '\0';
    return strcasecmp(filename, name) == 0;
}

bool target_install(unsigned port, unsigned slot, unsigned expected_generation, const char *name,
                    const uint8_t *image, size_t size, bool replace,
                    char *message, size_t message_size) {
    if(!valid_filename(name) || size % VMU_BLOCK_SIZE ||
       size < 2 * VMU_BLOCK_SIZE || size > GAME_MAX_BLOCKS * VMU_BLOCK_SIZE) {
        snprintf(message, message_size, "Invalid VMU filename or VMS length.");
        return false;
    }

    if(vmufs_mutex_lock() != 0) {
        snprintf(message, message_size, "VMU filesystem is busy.");
        return false;
    }

    struct mounted_vmu target;
    struct filesystem fs = {0};
    const char *error = NULL;
    bool write_started = false;
    enum target_presence presence = get_target(port, slot, &target);
    if(presence != TARGET_READY) {
        error = presence == TARGET_NO_CONTROLLER ? "No controller on that port." : "No VMU in that slot.";
        goto done;
    }
    if(target.generation != expected_generation) {
        error = "VMU changed during the upload. Retry with the current card.";
        goto done;
    }

    error = read_directory(&target, &fs);
    if(error)
        goto done;
    if(!read_block(&target, fs.root.fat_loc, fs.fat)) {
        error = "Could not read the VMU FAT.";
        goto done;
    }

    int owner[ROOT_BLOCK + 1];
    if(!collect_owners(&fs, owner)) {
        error = "VMU has an inconsistent FAT or directory.";
        goto done;
    }

    int game = -1, empty = -1;
    unsigned entries = fs.root.dir_size * ENTRIES_PER_BLOCK;
    for(unsigned i = 0; i < entries; ++i) {
        const vmu_dir_t *entry = &fs.directory[i];
        if(!entry->filetype) {
            if(empty < 0)
                empty = i;
        } else if(entry->filetype == VMU_FILE_GAME) {
            if(game >= 0) {
                error = "VMU contains multiple game entries.";
                goto done;
            }
            game = i;
        } else if(filename_matches(entry, name)) {
            error = "A VMU data file already uses that name.";
            goto done;
        }
    }

    if(game >= 0 && !replace) {
        error = "VMU already has a game. Use --replace to overwrite it.";
        goto done;
    }
    int index = game >= 0 ? game : empty;
    if(index < 0) {
        error = "VMU directory is full.";
        goto done;
    }

    unsigned blocks = size / VMU_BLOCK_SIZE;
    if(blocks > fs.root.blk_cnt) {
        error = "Game exceeds the VMU user area.";
        goto done;
    }
    for(unsigned block = 0; block < blocks; ++block) {
        bool reclaimable = game >= 0 && owner[block] == game;
        if(!reclaimable && fs.fat[block] != VMU_FAT_UNALLOCATED) {
            error = "VMU needs contiguous free space from block 0. Back up and move data files.";
            goto done;
        }
    }

    /* Keep the existing game entry in its original directory block. Reclaim only
       its validated chain and retain every FAT entry belonging to other files. */
    uint16_t old_fat[ROOT_BLOCK + 1];
    memcpy(old_fat, fs.fat, sizeof(old_fat));
    if(game >= 0) {
        for(unsigned block = 0; block < fs.root.blk_cnt; ++block) {
            if(owner[block] == game)
                fs.fat[block] = VMU_FAT_UNALLOCATED;
        }
    }
    for(unsigned block = 0; block < blocks; ++block)
        fs.fat[block] = block + 1 < blocks ? block + 1 : VMU_FAT_LAST_IN_FILE;

    vmu_dir_t *entry = &fs.directory[index];
    memset(entry, 0, sizeof(*entry));
    entry->filetype = VMU_FILE_GAME;
    memcpy(entry->filename, name, strlen(name));
    entry->filesize = blocks;
    entry->hdroff = 1;
    vmufs_dir_fill_time(entry);

    /* Check the payload before publishing its metadata. The game starts at a fixed
       address, so replacing it in place cannot be made atomic on flash. */
    for(unsigned remaining = blocks; remaining; --remaining) {
        unsigned block = remaining - 1;
        write_started = true;
        if(!write_verified(&target, block, image + block * VMU_BLOCK_SIZE)) {
            error = "Game block write or verification failed. Check the VMU before ejecting.";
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

done:
    free(fs.directory);
    if(presence == TARGET_READY && !still_mounted(&target))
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
