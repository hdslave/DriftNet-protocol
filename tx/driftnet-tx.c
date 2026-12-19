// driftnet-tx: 16ch test tones for v0 or the paired DriftOS flows, optionally
// with stereo buses (-B) and the stereo layout (-S): 16 tracks as true L/R
// pairs on four flows (payload type 97) and the dry input on the bus flow.
// -N sends the same layout at 44.1 kHz (payload type 98), like DriftOS.
// -Z n leaves all but the first n source channels silent.
// -V sends six VBAN PCM24 streams in Emberline order on UDP 6980.
// -P adds a repair packet to each tick, -X n drops one packet every n ticks.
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
#include <mach/mach.h>
#include <mach/mach_time.h>

// Match the hardware sender's periodic scheduling in native Mac tests.
// Only the optional test source uses this policy, never the file writer.
static int request_periodic(void) {
  mach_timebase_info_data_t scale;
  if (mach_timebase_info(&scale) != KERN_SUCCESS || !scale.numer)
    return -1;
  uint32_t ms = (uint32_t)(1000000ULL * scale.denom / scale.numer);
  thread_time_constraint_policy_data_t policy = {ms, ms / 10, ms / 5, 1};
  thread_port_t thread = mach_thread_self();
  int status = thread_policy_set(thread, THREAD_TIME_CONSTRAINT_POLICY,
                                 (thread_policy_t)&policy, THREAD_TIME_CONSTRAINT_POLICY_COUNT);
  mach_port_deallocate(mach_task_self(), thread);
  return status;
}
#endif

#ifndef M_PI
#define M_PI 3.14159265358979323846
#endif

#define CH 16
#define BUS_CH 6
#define INPUT_CH 2
#define FLOW_CH 8
#define MAX_CH (2 * CH + BUS_CH + INPUT_CH)
/* 48 kHz, or the engine's own 44.1 kHz with -N. */
static int RATE = 48000;

static uint64_t now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

static void put24(uint8_t *data, size_t *at, int32_t s) {
  data[(*at)++] = (uint8_t)((uint32_t)s >> 24);
  data[(*at)++] = (uint8_t)((uint32_t)s >> 16);
  data[(*at)++] = (uint8_t)((uint32_t)s >> 8);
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

/* Independent test sender for the Emberline TRACKS layout. The same
   interleaved source is also written to the optional S32LE reference. */
static int send_vban(int fd, const struct sockaddr_in *dst, uint32_t count,
                     int32_t samples[48][MAX_CH]) {
  static const char names[6][16] = {"SP16-MASTER", "SP16-T01-04", "SP16-T05-08",
                                    "SP16-T09-12", "SP16-T13-16", "SP16-BUSES"};
  static const int base[] = {32, 0, 8, 16, 24, 34};
  for (int i = 0; i < 6; ++i) {
    uint8_t pkt[28 + 48 * 8 * 3] = {'V', 'B', 'A', 'N', 16, 47, 0, 2};
    const int channels = i == 0 ? 2 : i == 5 ? 6 : 8;
    pkt[6] = (uint8_t)(channels - 1);
    memcpy(pkt + 8, names[i], 16);
    for (int k = 0; k < 4; ++k)
      pkt[24 + k] = (uint8_t)(count >> (8 * k));
    size_t at = 28;
    for (int f = 0; f < 48; ++f)
      for (int c = 0; c < channels; ++c) {
        uint32_t sample = (uint32_t)samples[f][base[i] + c];
        for (int j = 1; j <= 3; ++j)
          pkt[at++] = (uint8_t)(sample >> (8 * j));
      }
    if (sendto(fd, pkt, at, 0, (const struct sockaddr *)dst, sizeof(*dst)) < 0)
      return -1;
  }
  return 0;
}

int main(int argc, char **argv) {
  const char *group = "239.16.0.16";
  const char *refpath = NULL;
  int port = 0, secs = 20, fpp = 24, ttl = 1, opt;
  int port_set = 0;
  int split = 0, periodic = 0, gap = 0, bus_gap = 0, buses = 0, stereo = 0, upper_gap = 0;
  int vban = 0, repair = 0, drop = 0, loud = MAX_CH;
  while ((opt = getopt(argc, argv, "VBRGHSKNPX:Z:sg:p:d:f:t:r:")) != -1) {
    switch (opt) {
    case 'V':
      vban = stereo = buses = split = 1;
      RATE = 44100;
      break;
    case 'S':
      stereo = 1;
      break;
    case 'N':
      stereo = 1;
      RATE = 44100;
      break;
    case 'P':
      repair = 1;
      break;
    case 'X':
      drop = atoi(optarg);
      break;
    case 'Z':
      loud = atoi(optarg);
      break;
    case 'K':
      upper_gap = 1;
      break;
    case 'B':
      buses = 1;
      break;
    case 'R':
      periodic = 1;
      break;
    case 'H':
      bus_gap = 1;
      break;
    case 'G':
      gap = 1;
      break;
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
      fprintf(stderr, "usage: driftnet-tx [-V] [-R] [-G] [-s [-B [-H] [-S|-N [-K] [-P] [-X ticks]]]] [-Z channels] [-g group] [-p port] [-d secs] [-f frames/pkt] [-t ttl] [-r ref.raw]\n");
      return 1;
    }
  }

  if (vban && (repair || drop || gap || bus_gap || upper_gap)) {
    fprintf(stderr, "-V cannot be combined with RTP repair or gap options\n");
    return 1;
  }
  if ((periodic || gap) && (!split || refpath)) {
    fprintf(stderr, "-R and -G need -s without a reference file\n");
    return 1;
  }
#ifndef __APPLE__
  if (periodic) {
    fprintf(stderr, "-R is for macOS timing tests\n");
    return 1;
  }
#endif
  if (bus_gap && (!buses || refpath || gap)) {
    fprintf(stderr, "-H needs -B without -G or a reference file\n");
    return 1;
  }
  if (buses && !split) {
    fprintf(stderr, "-B needs -s\n");
    return 1;
  }
  if (stereo && !buses) {
    fprintf(stderr, "-S and -N need -s -B\n");
    return 1;
  }
  if ((repair || drop) && (!stereo || gap || bus_gap || upper_gap || drop < 0)) {
    fprintf(stderr, "-P and -X need -S or -N without another gap\n");
    return 1;
  }
  if (upper_gap && (!stereo || refpath || gap)) {
    fprintf(stderr, "-K needs -S without -G or a reference file\n");
    return 1;
  }
  /* Source channels: tracks (16 mono, or 16 L/R pairs), then six bus
     channels and, in the stereo layout, the dry input L/R. */
  const int tracks = stereo ? 2 * CH : CH;
  const int channels = tracks + (buses ? BUS_CH : 0) + (stereo ? INPUT_CH : 0);
  const uint8_t pt = RATE == 44100 ? 98 : stereo ? 97 : 96;
  if (split)
    fpp = 48;
  if (!port_set)
    port = vban ? 6980 : split ? 5004 : 16160;
  if (port < 1 || port > 65535 - 2 * (split + buses + 2 * stereo + repair) || secs < 1 || secs > 36000 ||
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
  uint8_t bus[12 + 48 * (BUS_CH + INPUT_CH) * 3];
  uint8_t upper[12 + 48 * FLOW_CH * 3];
  uint8_t side[2][12 + 48 * FLOW_CH * 3]; /* stereo tracks 9-12 and 13-16 */
  if ((size_t)fpp * CH * 3 + 12 > sizeof(pkt)) {
    fprintf(stderr, "frames/pkt too large\n");
    return 1;
  }
  int32_t vban_samples[48][MAX_CH];
  uint8_t fix[16 + 48 * FLOW_CH * 3]; /* repair: covered flows, XOR of their payloads */
  uint16_t seq = 0;
  uint32_t ssrc = (uint32_t)rand() ^ (uint32_t)getpid() ^ (uint32_t)now_ns();
  double phase[MAX_CH] = {0};
  double step[MAX_CH];
  for (int c = 0; c < channels; c++)
    step[c] = 2.0 * M_PI * (200 + c * 50) / RATE;

  uint64_t interval = (uint64_t)fpp * 1000000000u / RATE;
#ifdef __APPLE__
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  if (periodic && request_periodic() != KERN_SUCCESS) {
    fprintf(stderr, "time constraint unavailable\n");
    return 1;
  }
#endif
  uint64_t max_late = 0, t0 = now_ns();
  long total_frames = (long)secs * RATE;
  if (split) /* whole packets only, also at 44.1 kHz */
    total_frames -= total_frames % fpp;
  long sent_frames = 0, late = 0, npkt = 0, skipped = 0;
  while (sent_frames < total_frames) {
    int n = fpp;
    if (sent_frames + n > total_frames)
      n = (int)(total_frames - sent_frames);
    /* header */
    pkt[0] = 0x80;
    pkt[1] = (uint8_t)((npkt == 0 ? 0x80 : 0x00) | pt);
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
    int32_t frame[MAX_CH];
    size_t o = 12, hi = 12, extra = 12, sides[2] = {12, 12};
    if (buses) {
      memcpy(bus, pkt, 12);
      bus[8] ^= 0x40;
    }
    if (split) {
      memcpy(upper, pkt, 12);
      upper[8] ^= 0x80;
    }
    if (stereo) {
      for (int h = 0; h < 2; h++) {
        memcpy(side[h], pkt, 12);
        side[h][8] ^= h ? 0xa0 : 0x20;
      }
    }
    for (int i = 0; i < n; i++) {
      for (int c = 0; c < channels; c++) {
        phase[c] += step[c];
        frame[c] = c < loud ? (int32_t)(sin(phase[c]) * 0.8 * 2147483647.0) & ~0xFF : 0;
      }
      if (vban) {
        memcpy(vban_samples[i], frame, sizeof(vban_samples[i]));
      } else if (stereo) {
        /* Eight channels (four L/R tracks) per flow: 5004, 5006, then the
           two auxiliary flows. The samples are sent unchanged. */
        uint8_t *flow[4] = {pkt, upper, side[0], side[1]};
        size_t *at[4] = {&o, &hi, &sides[0], &sides[1]};
        for (int c = 0; c < tracks; c++)
          put24(flow[c / FLOW_CH], at[c / FLOW_CH], frame[c]);
      } else {
        for (int t = 0; t < CH; t++) {
          if (split && t >= CH / 2)
            put24(upper, &hi, frame[t]);
          else
            put24(pkt, &o, frame[t]);
        }
      }
      for (int c = tracks; c < channels; c++)
        put24(bus, &extra, frame[c]);
      if (ref && fwrite(frame, sizeof(*frame) * channels, 1, ref) != 1) {
        perror("fwrite ref");
        return 1;
      }
    }
    if (repair) {
      const uint8_t *all[5] = {pkt, upper, bus, side[0], side[1]};
      memcpy(fix, pkt, 12);
      fix[1] = (uint8_t)((pkt[1] & 0x80) | 99);
      fix[8] ^= 0x60;
      memset(fix + 12, 0, sizeof(fix) - 12);
      fix[12] = 0x1f;
      for (int f = 0; f < 5; f++)
        for (size_t i = 12; i < o; i++)
          fix[i + 4] ^= all[f][i];
    }
    /* The flow this tick loses: 0-4 by port, 5 the repair packet. */
    int lose = drop && npkt % drop == drop - 1 ? (int)(npkt / drop % (5 + repair)) : -1;
    skipped += lose >= 0;
    const uint64_t deadline = t0 + (uint64_t)npkt * interval;
    sleep_until(deadline);
    const uint64_t first = now_ns();
    if (first > deadline + interval)
      late++;
    if (first > deadline + max_late)
      max_late = first - deadline;
    if (vban) {
      if (send_vban(fd, &dst, (uint32_t)npkt, vban_samples) < 0) {
        perror("sendto VBAN");
        return 1;
      }
      ++npkt;
      sent_frames += n;
      continue;
    }
    if (bus_gap && sent_frames >= 4 * RATE && sent_frames < 13 * RATE) {
      skipped++;
    } else if (buses && lose != 2) {
      dst.sin_port = htons((uint16_t)(port + 4));
      if (sendto(fd, bus, extra, 0, (struct sockaddr *)&dst, sizeof(dst)) < 0) {
        perror("sendto bus");
        return 1;
      }
    }
    /* Tracks 9-16 go after the bus and before tracks 1-8, like DriftOS. */
    if (upper_gap && sent_frames >= 4 * RATE && sent_frames < 13 * RATE) {
      skipped += 2;
    } else if (stereo) {
      for (int h = 0; h < 2; h++) {
        if (lose == 3 + h)
          continue;
        dst.sin_port = htons((uint16_t)(port + 6 + 2 * h));
        if (sendto(fd, side[h], sides[h], 0, (struct sockaddr *)&dst, sizeof(dst)) < 0) {
          perror("sendto tracks 9-16");
          return 1;
        }
      }
    }
    dst.sin_port = htons((uint16_t)port);
    ssize_t w = lose == 0 ? 0 : sendto(fd, pkt, o, 0, (struct sockaddr *)&dst, sizeof(dst));
    if (w >= 0 && split) {
      /* Match the two DriftOS send slots without accumulating sleep error. */
      const uint64_t trailing = deadline + interval / 2;
      sleep_until(trailing);
      const uint64_t second = now_ns();
      if (second > trailing + interval)
        late++;
      if (second > trailing + max_late)
        max_late = second - trailing;
      dst.sin_port = htons((uint16_t)(port + 2));
      /* Suppress tracks 9–16 from second 4 to 13 for recovery tests. */
      if (gap && sent_frames >= 4 * RATE && sent_frames < 13 * RATE)
        skipped++;
      else if (lose != 1)
        w = sendto(fd, upper, hi, 0, (struct sockaddr *)&dst, sizeof(dst));
    }
    if (w >= 0 && repair && lose != 5) {
      dst.sin_port = htons((uint16_t)(port + 10));
      w = sendto(fd, fix, sizeof(fix), 0, (struct sockaddr *)&dst, sizeof(dst));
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
  fprintf(stderr, "tx: worst scheduled send %llu us late\n", (unsigned long long)(max_late / 1000));
  fprintf(stderr, "tx: %ld packets, %ld frames, %ld late\n", npkt * (vban ? 6 : 1 + split + buses + 2 * stereo + repair) - skipped, sent_frames, late);
  return 0;
}
