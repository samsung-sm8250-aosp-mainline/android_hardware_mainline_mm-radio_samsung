// SPDX-License-Identifier: GPL-3.0-only
#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <stdint.h>
#include <string.h>
#include <sys/time.h>
#include <unistd.h>

/* One outstanding request per private socket. */
static int request(int fd, struct nlmsghdr *msg)
{
    struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
    struct {
        struct nlmsghdr hdr;
        struct nlmsgerr ack;
    } reply = {0};

    msg->nlmsg_flags |= NLM_F_REQUEST | NLM_F_ACK;
    if (sendto(fd, msg, msg->nlmsg_len, 0, (void *)&kernel, sizeof(kernel)) < 0)
        return -errno;
    ssize_t n = TEMP_FAILURE_RETRY(recv(fd, &reply, sizeof(reply), 0));
    if (n < 0)
        return -errno;
    if (n < (ssize_t)sizeof(reply) || reply.hdr.nlmsg_type != NLMSG_ERROR)
        return -EPROTO;
    return reply.ack.error;
}

static int set_link(int fd, unsigned index, int mtu)
{
    struct {
        struct nlmsghdr hdr;
        struct ifinfomsg info;
        struct rtattr attr;
        uint32_t mtu;
    } msg = {
        .hdr = { .nlmsg_type = RTM_NEWLINK,
                 .nlmsg_len = mtu ? sizeof(msg) : NLMSG_LENGTH(sizeof(struct ifinfomsg)) },
        .info = { .ifi_index = index, .ifi_change = IFF_UP, .ifi_flags = mtu ? IFF_UP : 0 },
        .attr = { .rta_type = IFLA_MTU, .rta_len = RTA_LENGTH(sizeof(uint32_t)) },
        .mtu = mtu,
    };
    return request(fd, &msg.hdr);
}

static int address(int fd, unsigned index, int family, const void *ip, int prefix, int op)
{
    unsigned size = family == AF_INET ? 4 : 16;
    struct {
        struct nlmsghdr hdr;
        struct ifaddrmsg info;
        struct rtattr attr;
        unsigned char data[16];
    } msg = {
        .hdr = { .nlmsg_type = op,
                 .nlmsg_len = NLMSG_LENGTH(sizeof(struct ifaddrmsg)) + RTA_LENGTH(size),
                 .nlmsg_flags = op == RTM_NEWADDR ? NLM_F_CREATE | NLM_F_REPLACE : 0 },
        .info = { .ifa_index = index, .ifa_family = family, .ifa_prefixlen = prefix },
        .attr = { .rta_type = IFA_LOCAL, .rta_len = RTA_LENGTH(size) },
    };
    memcpy(msg.data, ip, size);
    return request(fd, &msg.hdr);
}

static int flush(int fd, unsigned index, const char *name)
{
    struct ifaddrs *list;
    int ret = 0;

    if (getifaddrs(&list))
        return -errno;
    for (struct ifaddrs *p = list; p; p = p->ifa_next) {
        if (!p->ifa_addr || !p->ifa_netmask || strcmp(p->ifa_name, name))
            continue;
        int family = p->ifa_addr->sa_family;
        if (family == AF_INET) {
            struct sockaddr_in *a = (void *)p->ifa_addr, *m = (void *)p->ifa_netmask;
            if ((ntohl(a->sin_addr.s_addr) >> 16) == 0xa9fe)
                continue;
            ret = address(fd, index, family, &a->sin_addr,
                          __builtin_popcount(m->sin_addr.s_addr), RTM_DELADDR);
        } else if (family == AF_INET6) {
            struct sockaddr_in6 *a = (void *)p->ifa_addr, *m = (void *)p->ifa_netmask;
            if (IN6_IS_ADDR_LINKLOCAL(&a->sin6_addr))
                continue;
            int prefix = 0;
            for (unsigned i = 0; i < 16; i++)
                prefix += __builtin_popcount(m->sin6_addr.s6_addr[i]);
            ret = address(fd, index, family, &a->sin6_addr, prefix, RTM_DELADDR);
        }
        if (ret == -EADDRNOTAVAIL)
            ret = 0;
        if (ret)
            break;
    }
    freeifaddrs(list);
    return ret;
}

/* mtu == 0 tears down the last bearer on this interface. */
int mm_radio_link(const char *name, int mtu, const char *const *ips,
                  const int *prefixes, size_t count)
{
    unsigned index = if_nametoindex(name);
    if (!index || !strcmp(name, "lo"))
        return -ENODEV;
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    if (fd < 0)
        return -errno;
    struct timeval timeout = { .tv_sec = 2 };
    int ret = setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ? -errno : 0;
    if (!ret && mtu) {
        ret = set_link(fd, index, mtu);
        if ((ret == -EINVAL || ret == -ERANGE) && mtu > 1280) {
            mtu = 1280;
            ret = set_link(fd, index, mtu);
        }
    }
    if (!ret)
        ret = flush(fd, index, name);
    for (size_t i = 0; !ret && i < count; i++) {
        unsigned char ip[16];
        int family = strchr(ips[i], ':') ? AF_INET6 : AF_INET;
        if (inet_pton(family, ips[i], ip) != 1 || prefixes[i] < 0 ||
            prefixes[i] > (family == AF_INET ? 32 : 128))
            ret = -EINVAL;
        else
            ret = address(fd, index, family, ip, prefixes[i], RTM_NEWADDR);
    }
    if (!mtu || ret) {
        int down = set_link(fd, index, 0);
        if (!ret)
            ret = down;
    }
    close(fd);
    return ret ? ret : mtu;
}
