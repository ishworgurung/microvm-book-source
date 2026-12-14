/*
 * init.c: the guest's /init, the first program the kernel runs.
 *
 * It prints how long the kernel took to boot, a few facts the
 * kernel learned from the VMM, and then either reboots (which
 * stops the VM) or, with labexit=shell on the kernel command
 * line, starts /bin/sh on the serial console (ttyS0) and reboots
 * when it exits.
 *
 * The kernel passes unknown key=value boot options to /init as
 * environment variables, which is how labexit and labmode arrive.
 * With labmode=rng (chapter 4), /init reads 1 MiB from the
 * virtio-rng device and prints how long the read took.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <time.h>
#include <unistd.h>
#include <termios.h>
#include <errno.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/wait.h>


static double uptime(void) {
  struct timespec ts;
  clock_gettime(CLOCK_BOOTTIME, &ts);
  return ts.tv_sec + ts.tv_nsec / 1e9;
}

/* Print `label` and the first line of `path` that starts with
 * `key` (or the first line, if key is NULL). */
static void show(const char *label, const char *path,
                 const char *key) {
  char line[512];
  FILE *f = fopen(path, "r");
  if (!f) {
    printf("  %-10s (no %s)\n", label, path);
    return;
  }
  while (fgets(line, sizeof line, f)) {
    if (key && strncmp(line, key, strlen(key)))
      continue;
    line[strcspn(line, "\n")] = 0;
    printf("  %-10s %s\n", label, line);
    break;
  }
  fclose(f);
}

/* Read a file into buf as a C string; -1 if it cannot. */
static int slurp(const char *path, char *buf, size_t len) {
  int fd = open(path, O_RDONLY);
  if (fd < 0)
    return -1;
  ssize_t n = read(fd, buf, len - 1);
  close(fd);
  buf[n > 0 ? n : 0] = 0;
  return n < 0 ? -1 : 0;
}

/* labmode=rng: read 32 bytes from /dev/hwrng and print them,
 * then time a read of 1 MiB in 4 KiB pieces. */
static void read_hwrng(void) {
  char cur[64] = "";
  slurp("/sys/class/misc/hw_random/rng_current", cur, sizeof cur);
  cur[strcspn(cur, "\n")] = 0;
  int fd = open("/dev/hwrng", O_RDONLY);
  unsigned char b[32];
  if (fd < 0 || read(fd, b, sizeof b) != (ssize_t)sizeof b) {
    printf("[init] rng: /dev/hwrng: %s\n", strerror(errno));
    if (fd >= 0)
      close(fd);
    return;
  }
  printf("[init] rng: hwrng=%s, 32 bytes: ", cur);
  for (size_t i = 0; i < sizeof b; i++)
    printf("%02x", b[i]);
  printf("\n");
  double t = uptime();
  size_t total = 0;
  char big[4096];
  while (total < (1 << 20)) {
    ssize_t n = read(fd, big, sizeof big);
    if (n <= 0)
      break;
    total += n;
  }
  printf("[init] rng: read %zu KiB in %.1f ms\n", total >> 10,
         (uptime() - t) * 1e3);
  close(fd);
}

int main(void) {
  double t0 = uptime();
  mount("proc", "/proc", "proc", 0, NULL);
  mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
  mount("sysfs", "/sys", "sysfs", 0, NULL);
  setvbuf(stdout, NULL, _IOLBF, 0);
  printf("INIT-START at %.3f s (kernel boot time before PID 1)\n",
         t0);

  printf("[init] task info\n");
  show("cpus", "/sys/devices/system/cpu/online", NULL);
  show("cpuinfo", "/proc/cpuinfo", "model name");
  show("memory", "/proc/meminfo", "MemTotal");
  show("cmdline", "/proc/cmdline", NULL);
  show("clock", "/sys/devices/system/clocksource/"
                "clocksource0/current_clocksource", NULL);

  const char *mode = getenv("labmode");
  if (mode && !strcmp(mode, "rng"))
    read_hwrng();

  const char *ex = getenv("labexit");
  if (ex && !strcmp(ex, "shell")) {
    pid_t pid = fork();
    if (pid == 0) {
      setsid();                       /* a session of its own */
      /* ttyS0, not /dev/console: the console can never be a
       * controlling terminal, and without one sh has no job
       * control. Opening a tty after setsid() makes it ours. */
      int fd = open("/dev/ttyS0", O_RDWR);
      dup2(fd, 0), dup2(fd, 1), dup2(fd, 2);
      execl("/bin/sh", "sh", NULL);
      perror("[init] /bin/sh");
      _exit(127);
    }
    waitpid(pid, NULL, 0);
  }

  printf("INIT-DONE at %.3f s, exit=reboot\n", uptime());
  tcdrain(1); /* let the console finish before the reset */
  sync();
  reboot(RB_AUTOBOOT); /* reboot=k: the i8042 reset stops the VM */
  return 0;
}
