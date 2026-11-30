#include <kos/dbgio.h>
#include <kos/init.h>
#include <kos/mutex.h>
#include <kos/net.h>
#include <kos/thread.h>
#include <kos/timer.h>
#include <dc/biosfont.h>
#include <dc/video.h>
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include "vmu_target.h"

KOS_INIT_FLAGS(INIT_DEFAULT | INIT_NET);

enum {
    SERVER_PORT = 17421,
    PROTOCOL_VERSION = 2,
    DISCOVERY_TAG_SIZE = 8,
    DISCOVERY_SIZE = DISCOVERY_TAG_SIZE + 8,
    REQUEST_TAG_SIZE = 4,
    FILE_PROTOCOL_VERSION = 1,
    LIST_REQUEST_SIZE = 8,
    READ_REQUEST_SIZE = 20,
    UPLOAD_REPLACE = 1,
    UPLOAD_DATA = 2,
    HEADER_SIZE = 28,
    BLOCK_SIZE = 512,
    MAX_GAME_SIZE = 128 * BLOCK_SIZE,
    TRANSFER_MS = 15000,
    REPLY_MS = 2000,
    SCREEN_WIDTH = 640,
    LINE_CHARS = 46,
    STATUS_FIRST_ROW = 9,
    SCREEN_ROWS = 12,
};

struct request {
    unsigned port, slot;
    bool replace, data;
    uint32_t size, crc;
    char name[13];
};

struct slot_view {
    struct target_info info;
    unsigned generation;
    bool scanned;
};

static mutex_t io_lock = MUTEX_INITIALIZER;
static mutex_t status_lock = MUTEX_INITIALIZER;
static char last_status[128] = "Starting receiver";
static uint8_t image[TARGET_FILE_MAX];

static void set_status(const char *message) {
    mutex_lock(&status_lock);
    snprintf(last_status, sizeof(last_status), "%s", message);
    mutex_unlock(&status_lock);
}

static uint32_t read_be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | p[3];
}

static uint32_t crc32(const uint8_t *data, size_t size) {
    uint32_t crc = UINT32_MAX;
    for(size_t i = 0; i < size; ++i) {
        crc ^= data[i];
        for(unsigned bit = 0; bit < 8; ++bit)
            crc = (crc >> 1) ^ ((crc & 1) ? UINT32_C(0xedb88320) : 0);
    }
    return ~crc;
}

static bool filename_byte(uint8_t c) {
    return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
           (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-' || c == ' ';
}

static const char *parse_request(const uint8_t header[HEADER_SIZE], struct request *out) {
    if(memcmp(header, "VMUP", REQUEST_TAG_SIZE) != 0 || header[4] != PROTOCOL_VERSION)
        return "Unsupported upload protocol. Update the receiver and uploader together.";
    if(header[5] >= 4 || header[6] < 1 || header[6] > 2)
        return "Use a controller slot from A1 to D2";
    if(header[7] & ~(UPLOAD_REPLACE | UPLOAD_DATA))
        return "Unsupported upload flags";
    out->data = (header[7] & UPLOAD_DATA) != 0;
    out->size = read_be32(header + 8);
    if(out->size % BLOCK_SIZE ||
       (out->data ? out->size < BLOCK_SIZE || out->size > TARGET_FILE_MAX
                  : out->size < 2 * BLOCK_SIZE || out->size > MAX_GAME_SIZE))
        return out->data ? "Expected 1 to 254 complete VMS data blocks"
                         : "Expected 2 to 128 complete VMS game blocks";
    out->port = header[5];
    out->slot = header[6];
    out->replace = (header[7] & UPLOAD_REPLACE) != 0;
    out->crc = read_be32(header + 12);
    bool ended = false;
    for(size_t i = 0; i < 12; ++i) {
        uint8_t c = header[16 + i];
        if(c == 0)
            ended = true;
        else if(ended || !filename_byte(c))
            return "Invalid VMU filename";
        out->name[i] = (char)c;
    }
    out->name[12] = '\0';
    size_t name_length = strlen(out->name);
    if(!name_length || out->name[name_length - 1] == ' ' ||
       !strcmp(out->name, ".") || !strcmp(out->name, ".."))
        return "Invalid VMU filename";
    return NULL;
}

static bool would_block(void) {
    return errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR;
}

static bool receive_exact(int fd, void *dest, size_t remaining, uint64_t deadline) {
    uint8_t *next = dest;
    while(remaining && timer_ms_gettime64() < deadline) {
        ssize_t count = recv(fd, next, remaining, MSG_DONTWAIT);
        if(count > 0) {
            next += count;
            remaining -= (size_t)count;
        }
        else if(count < 0 && would_block())
            thd_sleep(10);
        else
            break;
    }
    return remaining == 0;
}

static bool send_exact(int fd, const void *source, size_t remaining, uint64_t deadline) {
    const uint8_t *next = source;
    while(remaining && timer_ms_gettime64() < deadline) {
        ssize_t count = send(fd, next, remaining, MSG_DONTWAIT);
        if(count > 0) {
            next += count;
            remaining -= (size_t)count;
        }
        else if(count < 0 && would_block())
            thd_sleep(10);
        else
            break;
    }
    return remaining == 0;
}

static void reply(int fd, bool ok, const char *message) {
    char line[160];
    size_t size = (size_t)snprintf(line, sizeof(line), "%s %.150s\n",
                                  ok ? "OK" : "ERR", message);
    send_exact(fd, line, size, timer_ms_gettime64() + REPLY_MS);
}

static void handle_upload(int fd, const uint8_t header[HEADER_SIZE], uint64_t deadline) {
    struct request req;
    const char *error = parse_request(header, &req);
    if(error) {
        reply(fd, false, error);
        return;
    }

    unsigned generation = target_generation(req.port, req.slot);
    char message[128];
    snprintf(message, sizeof(message), "Receiving %s for %c%u", req.name, 'A' + req.port, req.slot);
    set_status(message);
    if(!receive_exact(fd, image, req.size, deadline)) {
        set_status("Upload incomplete or timed out");
        reply(fd, false, "Upload incomplete or timed out");
        return;
    }
    if(crc32(image, req.size) != req.crc) {
        set_status("Upload CRC mismatch");
        reply(fd, false, "Upload CRC mismatch");
        return;
    }

    snprintf(message, sizeof(message), "Writing %s to %c%u", req.name, 'A' + req.port, req.slot);
    set_status(message);
    mutex_lock(&io_lock);
    bool ok = target_install(req.port, req.slot, generation, req.name, image, req.size,
                             req.replace, req.data, message, sizeof(message));
    mutex_unlock(&io_lock);
    set_status(message);
    reply(fd, ok, message);
}

static void handle_file_request(int fd, const uint8_t *header, bool list) {
    if(header[4] != FILE_PROTOCOL_VERSION || header[7] != 0) {
        reply(fd, false, "Unsupported file request.");
        return;
    }
    unsigned port = header[5], slot = header[6];
    if(port >= 4 || slot < 1 || slot > 2) {
        reply(fd, false, "Use a controller slot from A1 to D2");
        return;
    }

    char name[13] = {0};
    if(!list)
        memcpy(name, header + 8, sizeof(name) - 1);

    char message[128];
    uint8_t filename[12];
    size_t size = 0;
    unsigned generation = target_generation(port, slot);
    mutex_lock(&io_lock);
    bool ok = list ? target_list_files(port, slot, generation, image, sizeof(image), &size,
                                       message, sizeof(message))
                   : target_read_file(port, slot, generation, name, image, &size, filename,
                                      message, sizeof(message));
    mutex_unlock(&io_lock);
    set_status(message);
    if(!ok) {
        reply(fd, false, message);
        return;
    }
    if(size > sizeof(image)) {
        reply(fd, false, "VMU file response too large.");
        return;
    }

    char status[64];
    unsigned checksum = crc32(image, size);
    if(list)
        snprintf(status, sizeof(status), "OK %zu %08x\n", size, checksum);
    else {
        char encoded[2 * sizeof(filename) + 1];
        for(size_t i = 0; i < sizeof(filename); ++i)
            snprintf(encoded + 2 * i, 3, "%02x", (unsigned)filename[i]);
        snprintf(status, sizeof(status), "OK %zu %08x %s\n", size, checksum, encoded);
    }

    uint64_t deadline = timer_ms_gettime64() + TRANSFER_MS;
    if(!send_exact(fd, status, strlen(status), deadline) ||
       !send_exact(fd, image, size, deadline))
        set_status("File transfer incomplete or timed out");
}

static void handle_request(int fd) {
    uint8_t header[HEADER_SIZE];
    uint64_t deadline = timer_ms_gettime64() + TRANSFER_MS;
    if(!receive_exact(fd, header, REQUEST_TAG_SIZE, deadline)) {
        reply(fd, false, "Upload header incomplete or timed out");
        return;
    }
    if(!memcmp(header, "VMUS", REQUEST_TAG_SIZE)) {
        char slots[3];
        snprintf(slots, sizeof(slots), "%02X", (unsigned)target_slot_mask());
        reply(fd, true, slots);
        return;
    }
    bool list = !memcmp(header, "VMUL", REQUEST_TAG_SIZE);
    if(list || !memcmp(header, "VMUG", REQUEST_TAG_SIZE)) {
        size_t request_size = list ? LIST_REQUEST_SIZE : READ_REQUEST_SIZE;
        if(!receive_exact(fd, header + REQUEST_TAG_SIZE, request_size - REQUEST_TAG_SIZE, deadline)) {
            reply(fd, false, "File request incomplete or timed out");
            return;
        }
        handle_file_request(fd, header, list);
        return;
    }
    if(!receive_exact(fd, header + REQUEST_TAG_SIZE, HEADER_SIZE - REQUEST_TAG_SIZE, deadline)) {
        reply(fd, false, "Upload header incomplete or timed out");
        return;
    }
    handle_upload(fd, header, deadline);
}

static void *serve_discovery(void *arg) {
    int fd = (int)(intptr_t)arg;
    for(;;) {
        /* Leave room for an extra byte so oversized datagrams are rejected. */
        uint8_t packet[DISCOVERY_SIZE + 1];
        struct sockaddr_in client;
        socklen_t client_size = sizeof(client);
        ssize_t count = recvfrom(fd, packet, sizeof(packet), 0,
                                 (struct sockaddr *)&client, &client_size);
        if(count < 0) {
            thd_sleep(50);
            continue;
        }
        if(count != DISCOVERY_SIZE || memcmp(packet, "VMU2FIND", DISCOVERY_TAG_SIZE))
            continue;

        /* Echo the query nonce and reply from the listening port. */
        memcpy(packet, "VMU2HERE", DISCOVERY_TAG_SIZE);
        sendto(fd, packet, DISCOVERY_SIZE, MSG_DONTWAIT,
               (const struct sockaddr *)&client, client_size);
    }
    return NULL;
}

static bool start_discovery(const struct sockaddr_in *address) {
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if(fd < 0)
        return false;
    if(bind(fd, (const struct sockaddr *)address, sizeof(*address)) < 0 ||
       !thd_create(true, serve_discovery, (void *)(intptr_t)fd)) {
        close(fd);
        return false;
    }
    return true;
}

static void *serve(void *unused) {
    (void)unused;
    int listener = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if(listener < 0) {
        set_status("Could not open TCP socket");
        return NULL;
    }
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons(SERVER_PORT),
        .sin_addr.s_addr = htonl(INADDR_ANY),
    };
    if(bind(listener, (const struct sockaddr *)&address, sizeof(address)) < 0 ||
       listen(listener, 3) < 0) {
        set_status("Could not listen on TCP port 17421");
        close(listener);
        return NULL;
    }
    set_status(start_discovery(&address) ? "Ready to transfer VMU files" :
               "LAN discovery unavailable. Specify a host.");

    for(;;) {
        int client = accept(listener, NULL, NULL);
        if(client >= 0) {
            handle_request(client);
            close(client);
        }
        else if(!would_block()) {
            set_status("TCP accept failed, retrying");
            thd_sleep(250);
        }
    }
}

static void scan_changed_slot(struct slot_view slots[4][2], unsigned *cursor) {
    if(mutex_trylock(&io_lock) != 0)
        return;
    for(unsigned i = 0; i < 8; ++i) {
        unsigned index = (*cursor + i) % 8;
        unsigned port = index / 2;
        unsigned slot = index % 2;
        struct slot_view *view = &slots[port][slot];
        unsigned generation = target_generation(port, slot + 1);
        if(!view->scanned || view->generation != generation) {
            target_scan(port, slot + 1, &view->info);
            view->generation = generation;
            view->scanned = true;
            *cursor = (index + 1) % 8;
            break;
        }
    }
    mutex_unlock(&io_lock);
}

static void draw_line(unsigned row, const char *line, uint16_t color) {
    static char previous[SCREEN_ROWS][LINE_CHARS + 1];
    static uint16_t previous_color[SCREEN_ROWS];
    char text[LINE_CHARS + 1];
    snprintf(text, sizeof(text), "%-*.*s", LINE_CHARS, LINE_CHARS, line);
    if(color == previous_color[row] && !strcmp(previous[row], text))
        return;
    memcpy(previous[row], text, sizeof(text));
    previous_color[row] = color;
    bfont_draw_str_ex(vram_s + (40 + row * 30) * SCREEN_WIDTH + 40,
                      SCREEN_WIDTH, color, 0x08a3, 16, true, text);
}

static void draw_status(const char *message, uint16_t color) {
    char line[LINE_CHARS + 1];
    for(unsigned row = STATUS_FIRST_ROW; row < SCREEN_ROWS; ++row) {
        message += strspn(message, " ");
        size_t length = strnlen(message, LINE_CHARS);
        if(message[length] && message[length] != ' ') {
            size_t space = length;
            while(space && message[space] != ' ')
                --space;
            if(space)
                length = space;
        }
        memcpy(line, message, length);
        line[length] = '\0';
        draw_line(row, line, color);
        message += length;
    }
}

static const char *slot_label(const struct slot_view *view) {
    if(!view->scanned)
        return "checking";
    const struct target_info *info = &view->info;
    if(info->presence == TARGET_NO_CONTROLLER)
        return "-";
    if(info->presence == TARGET_NO_VMU)
        return "no VMU";
    if(!info->readable)
        return "unreadable";
    if(info->title[0])
        return info->title;
    return info->game[0] ? info->game : "no game";
}

static void draw_screen(const struct slot_view slots[4][2]) {
    const uint16_t white = 0xffff, accent = 0x7fdd, muted = 0xb5d6;
    char line[128];
    draw_line(0, "VMU Bridge", accent);
    const netif_t *nic = net_default_dev;
    if(nic && (nic->ip_addr[0] || nic->ip_addr[1] || nic->ip_addr[2] || nic->ip_addr[3])) {
        snprintf(line, sizeof(line), "IP %u.%u.%u.%u   TCP %u",
                 nic->ip_addr[0], nic->ip_addr[1], nic->ip_addr[2], nic->ip_addr[3], SERVER_PORT);
        draw_line(1, line, white);
    }
    else
        draw_line(1, nic ? "No IPv4 address. Check link and DHCP." : "Network adapter unavailable.", white);
    draw_line(3, "PORT  VMU SLOT 1         VMU SLOT 2", muted);
    for(unsigned port = 0; port < 4; ++port) {
        if(slots[port][0].scanned && slots[port][1].scanned &&
           slots[port][0].info.presence == TARGET_NO_CONTROLLER &&
           slots[port][1].info.presence == TARGET_NO_CONTROLLER) {
            snprintf(line, sizeof(line), "  %c   No controller", 'A' + port);
        }
        else {
            snprintf(line, sizeof(line), "  %c   %-17.16s  %-16.16s", 'A' + port,
                     slot_label(&slots[port][0]), slot_label(&slots[port][1]));
        }
        draw_line(4 + port, line, white);
    }
    mutex_lock(&status_lock);
    snprintf(line, sizeof(line), "%s", last_status);
    mutex_unlock(&status_lock);
    draw_status(line, accent);
}

int main(void) {
    dbgio_disable();
    vid_set_mode(DM_640x480, PM_RGB565);
    vid_clear(8, 20, 24);
    bfont_set_encoding(BFONT_CODE_ISO8859_1);
    target_init();

    if(!net_default_dev)
        set_status("Connect a Broadband Adapter and restart");
    else if(!thd_create(true, serve, NULL))
        set_status("Could not start the TCP receiver");

    struct slot_view slots[4][2] = {0};
    unsigned cursor = 0;
    for(;;) {
        scan_changed_slot(slots, &cursor);
        draw_screen(slots);
        thd_sleep(50);
    }
}
