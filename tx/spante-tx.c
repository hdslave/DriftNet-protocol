// spante-tx: 16ch test tones for v0 or the paired DriftOS flows.
// Sends RTP+L24 multicast, paced in real time, and writes the transmitted
// int32LE frames to a reference file for the bit-exact proof gate.
// MIT OR Apache-2.0. See LICENSE-MIT, LICENSE-APACHE.
#include <arpa/inet.h>
#include <errno.h>
#include <math.h>
#include <netinet/in.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <pthread/qos.h>
#endif

#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif

#define CH 16
#define RATE 48000

static uint64_t now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

static void sleep_until(uint64_t deadline) {
  uint64_t n = now_ns();
  if (n >= deadline)
    return;
  struct timespec ts;
  uint64_t d = deadline - n;
  ts.tv_sec = (time_t)(d / 1000000000u);
  ts.tv_nsec = (long)(d % 1000000000u);
  while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
  }
}

int main(int argc, char **argv) {
  const char *group = "239.16.0.16";
  const char *refpath = NULL;
  int port = 0, secs = 20, fpp = 24, ttl = 1, opt;
  int port_set = 0;
  int split = 0;
  while ((opt = getopt(argc, argv, "sg:p:d:f:t:r:")) != -1) {
    switch (opt) {
    case 's':
      split = 1;
      break;
    case 'g':
      group = optarg;
      break;
    case 'p':
      port = atoi(optarg);
      port_set = 1;
      break;
    case 'd':
      secs = atoi(optarg);
      break;
    case 'f':
      fpp = atoi(optarg);
      break;
    case 't':
      ttl = atoi(optarg);
      break;
    case 'r':
      refpath = optarg;
      break;
    default:
      fprintf(stderr, "usage: spante-tx [-s] [-g group] [-p port] [-d secs] [-f frames/pkt] [-t ttl] [-r ref.raw]\n");
      return 1;
    }
  }

  if (split)
    fpp = 48;
  if (!port_set)
    port = split ? 5004 : 16160;
  if (port < 1 || port > 65535 - 2 * split || secs < 1 || secs > 36000 ||
      fpp < 1 || fpp > 256 || ttl < 0 || ttl > 255) {
    fprintf(stderr, "invalid port, duration, packet size or ttl\n");
    return 1;
  }
  int fd = socket(AF_INET, SOCK_DGRAM, 0);
  if (fd < 0) {
    perror("socket");
    return 1;
  }
  unsigned char ttlb = (unsigned char)ttl;
  if (setsockopt(fd, IPPROTO_IP, IP_MULTICAST_TTL, &ttlb, sizeof(ttlb)) < 0) {
    perror("IP_MULTICAST_TTL");
    return 1;
  }
  struct sockaddr_in dst;
  memset(&dst, 0, sizeof(dst));
  dst.sin_family = AF_INET;
  dst.sin_port = htons((uint16_t)port);
  if (inet_pton(AF_INET, group, &dst.sin_addr) != 1) {
    fprintf(stderr, "bad group %s\n", group);
    return 1;
  }

  FILE *ref = NULL;
  if (refpath) {
    ref = fopen(refpath, "wb");
    if (!ref) {
      perror("fopen ref");
      return 1;
    }
  }

  uint8_t pkt[12 + 256 * CH * 3];
  uint8_t upper[12 + 48 * CH / 2 * 3];
  if ((size_t)fpp * CH * 3 + 12 > sizeof(pkt)) {
    fprintf(stderr, "frames/pkt too large\n");
    return 1;
  }
  uint16_t seq = 0;
  uint32_t ssrc = (uint32_t)rand() ^ (uint32_t)getpid() ^ (uint32_t)now_ns();
  double phase[CH] = {0};
  double step[CH];
  for (int c = 0; c < CH; c++)
    step[c] = 2.0 * M_PI * (200 + c * 50) / RATE;

  uint64_t interval = (uint64_t)fpp * 1000000000u / RATE;
#ifdef __APPLE__
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
#endif
  uint64_t t0 = now_ns();
  long total_frames = (long)secs * RATE;
  long sent_frames = 0, late = 0, npkt = 0;
  while (sent_frames < total_frames) {
    int n = fpp;
    if (sent_frames + n > total_frames)
      n = (int)(total_frames - sent_frames);
    /* header */
    pkt[0] = 0x80;
    pkt[1] = (npkt == 0 ? 0x80 : 0x00) | 96;
    pkt[2] = (uint8_t)(seq >> 8);
    pkt[3] = (uint8_t)seq;
    uint32_t ts = (uint32_t)sent_frames;
    pkt[4] = (uint8_t)(ts >> 24);
    pkt[5] = (uint8_t)(ts >> 16);
    pkt[6] = (uint8_t)(ts >> 8);
    pkt[7] = (uint8_t)ts;
    pkt[8] = (uint8_t)(ssrc >> 24);
    pkt[9] = (uint8_t)(ssrc >> 16);
    pkt[10] = (uint8_t)(ssrc >> 8);
    pkt[11] = (uint8_t)ssrc;
    /* payload + ref */
    int32_t frame[CH];
    size_t o = 12, hi = 12;
    if (split) {
      memcpy(upper, pkt, 12);
      upper[8] ^= 0x80;
    }
    for (int i = 0; i < n; i++) {
      for (int c = 0; c < CH; c++) {
        phase[c] += step[c];
        int32_t s = (int32_t)(sin(phase[c]) * 0.8 * 2147483647.0) & ~0xFF;
        frame[c] = s;
        int second = split && c >= CH / 2;
        size_t *at = second ? &hi : &o;
        uint8_t *data = second ? upper : pkt;
        data[(*at)++] = (uint8_t)((uint32_t)s >> 24);
        data[(*at)++] = (uint8_t)((uint32_t)s >> 16);
        data[(*at)++] = (uint8_t)((uint32_t)s >> 8);
      }
      if (ref && fwrite(frame, sizeof(frame), 1, ref) != 1) {
        perror("fwrite ref");
        return 1;
      }
    }
    const uint64_t deadline = t0 + (uint64_t)npkt * interval;
    sleep_until(deadline);
    if (now_ns() > deadline + interval)
      late++;
    dst.sin_port = htons((uint16_t)port);
    ssize_t w = sendto(fd, pkt, o, 0, (struct sockaddr *)&dst, sizeof(dst));
    if (w >= 0 && split) {
      /* Match the two DriftOS send slots without accumulating sleep error. */
      const uint64_t trailing = deadline + interval / 2;
      sleep_until(trailing);
      if (now_ns() > trailing + interval)
        late++;
      dst.sin_port = htons((uint16_t)(port + 2));
      w = sendto(fd, upper, hi, 0, (struct sockaddr *)&dst, sizeof(dst));
    }
    if (w < 0) {
      perror("sendto");
      return 1;
    }
    seq++;
    npkt++;
    sent_frames += n;
  }
  if (ref && fclose(ref) != 0) {
    perror("close ref");
    return 1;
  }
  fprintf(stderr, "tx: %ld packets, %ld frames, %ld late\n", npkt * (1 + split), sent_frames, late);
  return 0;
}
