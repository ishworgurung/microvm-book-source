/*
 * reads.c: the guest side of the book's "MMIO or PCI?".
 *
 * vmm4 starts it as the first process (rdinit=/reads). It reads
 * the virtio-blk disk, /dev/vda, `iters` times (20,000 unless the
 * kernel command line says iters=N), 4 KiB per read and one read
 * at a time, so that each read is one request, one kick and one
 * interrupt. Around the reads it prints two control lines, which
 * make vmm4 print how much each of KVM's counters for the vCPU
 * grew in between:
 *   @vmm4 stats begin
 *   @vmm4 stats end
 * Then it prints the disk's line from /proc/interrupts, which
 * shows how the interrupt reaches the guest, and reboots, which
 * stops vmm4.
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static double now_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

int main(void) {
  mount("proc", "/proc", "proc", 0, NULL);
  /* devtmpfs: the kernel creates /dev/vda and /dev/console. */
  mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
  int console = open("/dev/console", O_WRONLY);
  dup2(console, 1);
  dup2(console, 2);
  setvbuf(stdout, NULL, _IOLBF, 0);

  /* iters=N on the kernel command line: the kernel passes
   * unknown name=value options to the first process as
   * environment variables. */
  long iters = getenv("iters") ? atol(getenv("iters")) : 20000;

  /* O_DIRECT: skip the guest's page cache, so that every read
   * reaches the device. It needs a 4 KiB-aligned buffer and
   * offsets that are multiples of 4 KiB. */
  int fd = open("/dev/vda", O_RDONLY | O_DIRECT);
  if (fd < 0) {
    perror("[guest] /dev/vda");
    reboot(RB_AUTOBOOT);
  }
  off_t size = lseek(fd, 0, SEEK_END);
  void *buf = aligned_alloc(4096, 4096);

  printf("@vmm4 stats begin\n");
  tcdrain(1);
  double t0 = now_ms();
  for (long i = 0; i < iters; i++) {
    /* pread returns only when the data is there: one request
     * in flight at a time. */
    off_t off = (i * 4096) % (size - 4096);
    if (pread(fd, buf, 4096, off) != 4096) {
      perror("[guest] pread");
      break;
    }
  }
  double ms = now_ms() - t0;
  printf("@vmm4 stats end\n");
  tcdrain(1);
  printf("[guest] %ld reads of 4 KiB in %.1f ms, %.2f us each\n",
         iters, ms, ms * 1e3 / iters);

  /* The disk's interrupt line: its counts per CPU, then how it
   * is delivered (IO-APIC or PCI-MSIX) and its name. */
  char line[256];
  FILE *f = fopen("/proc/interrupts", "r");
  while (f && fgets(line, sizeof line, f))
    if (strstr(line, "virtio"))
      printf("[guest] /proc/interrupts:%s", line);
  /* The console sends its output from an interrupt handler;
   * wait until all of it has left, or the reset loses it. */
  tcdrain(1);
  reboot(RB_AUTOBOOT); /* reboot=k: the reset stops vmm4 */
  return 0;
}
