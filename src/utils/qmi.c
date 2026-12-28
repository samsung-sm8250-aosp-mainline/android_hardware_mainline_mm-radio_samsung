// SPDX-License-Identifier: GPL-3.0-only

#include <endian.h>
#include <errno.h>
#include <linux/qrtr.h>
#include <poll.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define QMI_HEADER_LEN 7
#define QMI_RESPONSE 2
#define QMI_MAX_LEN 4096

static int64_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000LL + ts.tv_nsec / 1000000;
}

static ssize_t receive(int fd, void* buf, size_t len, struct sockaddr_qrtr* from,
                       int64_t deadline) {
    for (;;) {
        int64_t left = deadline - now_ms();
        if (left <= 0) return -ETIMEDOUT;
        struct pollfd pfd = {.fd = fd, .events = POLLIN};
        int ret = poll(&pfd, 1, (int)left);
        if (ret == 0) return -ETIMEDOUT;
        if (ret < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        socklen_t from_len = sizeof(*from);
        ssize_t size = recvfrom(fd, buf, len, MSG_DONTWAIT, (struct sockaddr*)from, &from_len);
        if (size < 0) {
            if (errno == EINTR || errno == EAGAIN) continue;
            return -errno;
        }
        return size;
    }
}

static int find_modem(int fd, uint32_t service, struct sockaddr_qrtr* server, int64_t deadline) {
    struct sockaddr_qrtr local;
    socklen_t len = sizeof(local);
    if (getsockname(fd, (struct sockaddr*)&local, &len) < 0) return -errno;

    struct sockaddr_qrtr control = {
            .sq_family = AF_QIPCRTR, .sq_node = local.sq_node, .sq_port = QRTR_PORT_CTRL};
    struct qrtr_ctrl_pkt packet = {.cmd = htole32(QRTR_TYPE_NEW_LOOKUP)};
    packet.server.service = htole32(service);
    if (sendto(fd, &packet, sizeof(packet), 0, (struct sockaddr*)&control, sizeof(control)) < 0)
        return -errno;

    int found = 0;
    for (;;) {
        struct sockaddr_qrtr from;
        memset(&packet, 0, sizeof(packet));
        ssize_t size = receive(fd, &packet, sizeof(packet), &from, deadline);
        if (size < 0) return (int)size;
        if (from.sq_port != QRTR_PORT_CTRL || size < (ssize_t)sizeof(packet) ||
            packet.cmd != htole32(QRTR_TYPE_NEW_SERVER))
            continue;
        if (!packet.server.service && !packet.server.node && !packet.server.port)
            return found ? 0 : -ENODEV;
        if (!found && le32toh(packet.server.service) == service) {
            server->sq_family = AF_QIPCRTR;
            server->sq_node = le32toh(packet.server.node);
            server->sq_port = le32toh(packet.server.port);
            found = 1;
        }
    }
}

int mm_radio_qmi_open(uint32_t service, int timeout_ms) {
    int fd = socket(AF_QIPCRTR, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -errno;

    struct sockaddr_qrtr server = {};
    int ret = find_modem(fd, service, &server, now_ms() + timeout_ms);
    if (ret == 0 && connect(fd, (struct sockaddr*)&server, sizeof(server)) < 0) ret = -errno;
    if (ret < 0) {
        close(fd);
        return ret;
    }
    return fd;
}

int mm_radio_qmi_request(int fd, uint16_t transaction, uint16_t message, const uint8_t* tlvs,
                         size_t tlvs_len, uint8_t* reply, size_t reply_len, int timeout_ms) {
    uint8_t buf[QMI_MAX_LEN];
    if (tlvs_len > sizeof(buf) - QMI_HEADER_LEN) return -EMSGSIZE;

    struct sockaddr_qrtr server;
    socklen_t len = sizeof(server);
    if (getpeername(fd, (struct sockaddr*)&server, &len) < 0) return -errno;

    buf[0] = 0;
    buf[1] = transaction & 0xff;
    buf[2] = transaction >> 8;
    buf[3] = message & 0xff;
    buf[4] = message >> 8;
    buf[5] = tlvs_len & 0xff;
    buf[6] = tlvs_len >> 8;
    if (tlvs_len) memcpy(buf + QMI_HEADER_LEN, tlvs, tlvs_len);
    if (send(fd, buf, QMI_HEADER_LEN + tlvs_len, 0) < 0) return -errno;

    int64_t deadline = now_ms() + timeout_ms;
    for (;;) {
        struct sockaddr_qrtr from = {};
        ssize_t size = receive(fd, buf, sizeof(buf), &from, deadline);
        if (size < 0) return (int)size;
        if (from.sq_node != server.sq_node || from.sq_port != server.sq_port ||
            size < QMI_HEADER_LEN || buf[0] != QMI_RESPONSE ||
            (buf[1] | buf[2] << 8) != transaction || (buf[3] | buf[4] << 8) != message)
            continue;
        size_t body = buf[5] | buf[6] << 8;
        if (body > (size_t)size - QMI_HEADER_LEN) return -EPROTO;
        if (body > reply_len) return -EMSGSIZE;
        memcpy(reply, buf + QMI_HEADER_LEN, body);
        return (int)body;
    }
}
