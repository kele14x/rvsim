#include <arpa/inet.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <netinet/ip_icmp.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static unsigned short checksum(const unsigned char *packet, size_t len)
{
    unsigned int sum = 0;
    for (size_t i = 0; i < len; i++)
        sum += (unsigned int)packet[i] << (i % 2 == 0 ? 8 : 0);
    while (sum >> 16)
        sum = (sum & 0xffff) + (sum >> 16);
    return (unsigned short)~sum;
}

static const char *ping_peer(int fd)
{
    struct ifreq interface = { .ifr_name = "eth0" };
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(0xc0000202),
    };
    memcpy(&interface.ifr_addr, &address, sizeof(address));
    if (ioctl(fd, SIOCSIFADDR, &interface) < 0)
        return "address";
    address.sin_addr.s_addr = htonl(0xffffff00);
    memcpy(&interface.ifr_netmask, &address, sizeof(address));
    if (ioctl(fd, SIOCSIFNETMASK, &interface) < 0)
        return "netmask";
    if (ioctl(fd, SIOCGIFFLAGS, &interface) < 0)
        return "get-flags";
    interface.ifr_flags |= IFF_UP;
    if (ioctl(fd, SIOCSIFFLAGS, &interface) < 0)
        return "bring-up";

    const struct timeval timeout = { .tv_sec = 5 };
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) < 0)
        return "timeout";
    address.sin_addr.s_addr = htonl(0xc0000201);
    unsigned char request[] = { ICMP_ECHO, 0, 0, 0, 0x12, 0x34, 0x35, 0xa7, 'r', 'v', 's', 'i', 'm' };
    unsigned short sum = checksum(request, sizeof(request));
    request[2] = (unsigned char)(sum >> 8);
    request[3] = (unsigned char)sum;
    if (sendto(fd, request, sizeof(request), 0, (struct sockaddr *)&address, sizeof(address)) != (ssize_t)sizeof(request))
        return "send";

    unsigned char reply[80];
    struct sockaddr_in sender;
    socklen_t sender_len = sizeof(sender);
    ssize_t received = recvfrom(fd, reply, sizeof(reply), 0, (struct sockaddr *)&sender, &sender_len);
    if (received < 0)
        return "receive";
    if (received < 20 || reply[0] >> 4 != 4 || sender_len != sizeof(sender) ||
        sender.sin_family != AF_INET || sender.sin_addr.s_addr != address.sin_addr.s_addr)
        return "ipv4-reply";
    size_t header = (reply[0] & 0xf) * 4;
    if (header < 20 || (size_t)received != header + sizeof(request) ||
        reply[header] != ICMP_ECHOREPLY || reply[header + 1] != 0 ||
        checksum(reply + header, sizeof(request)) != 0 ||
        memcmp(reply + header + 4, request + 4, sizeof(request) - 4) != 0)
        return "echo-reply";

    struct arpreq arp = { .arp_dev = "eth0" };
    memcpy(&arp.arp_pa, &address, sizeof(address));
    const unsigned char peer_mac[] = { 0x02, 0, 0, 0, 0, 1 };
    if (ioctl(fd, SIOCGARP, &arp) < 0 || !(arp.arp_flags & ATF_COM) ||
        arp.arp_ha.sa_family != ARPHRD_ETHER ||
        memcmp(arp.arp_ha.sa_data, peer_mac, sizeof(peer_mac)) != 0)
        return "arp";
    return NULL;
}

int main(void)
{
    int fd = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    const char *failure = fd < 0 ? "socket" : ping_peer(fd);
    if (fd >= 0)
        close(fd);
    if (failure != NULL)
        printf("RVSIM_NET_FAIL stage=%s\n", failure);
    else
        puts("RVSIM_NET_OK");
    fflush(stdout);
    for (;;)
        pause();
}
