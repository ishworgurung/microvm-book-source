/*
 * balloon.c: the guest side of chapter 4's balloon demo.
 *
 * vmm4 starts it as the first process (rdinit=/balloon). It
 * plays the four moments of Figure 4.25 with one C program:
 *
 *   1  malloc KEEP + TEMP MiB and write to every page
 *   2  free the TEMP MiB (glibc gives them back with munmap)
 *   3  ask the host for a balloon of TEMP MiB and wait until
 *      the driver holds it (mode "report": wait for free page
 *      reporting instead, with no balloon)
 *   4  malloc TEMP MiB again and write to every page, in a
 *      child process, so that an OOM kill shows as its status
 *
 * At each moment it prints what the program and the guest
 * kernel see (/proc/meminfo, the balloon's `actual`) and asks
 * vmm4 to print what the host sees (host RAM behind guest
 * memory). Lines from this program start with [guest]; vmm4's
 * start with [vmm4]; the guest kernel's carry a timestamp.
 *
 * The program also plays the host operator's part: it asks
 * vmm4 for a balloon by printing a control line that starts
 * with "@vmm4" (vmm4 reads the console anyway), and vmm4
 * answers questions on the console's input. A real host sets
 * the balloon target through its VMM's API instead.
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <termios.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/wait.h>

#define MiB (1UL << 20)
#define PAGE 4096UL

static double now(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec + ts.tv_nsec / 1e9;
}

/* One field of /proc/meminfo, in MiB. */
static long meminfo(const char *key) {
  char line[256];
  long kb = -1;
  FILE *f = fopen("/proc/meminfo", "r");
  while (f && fgets(line, sizeof line, f))
    if (!strncmp(line, key, strlen(key)))
      kb = strtol(line + strlen(key) + 1, NULL, 10);
  if (f)
    fclose(f);
  return kb / 1024;
}

/* The balloon's `actual`, in MiB: ask vmm4 on the console and
 * read its answer from the console's input. */
static long actual_mib(void) {
  char line[64];
  unsigned long pages = 0;
  printf("@vmm4 actual?\n");
  while (fgets(line, sizeof line, stdin))
    if (sscanf(line, "@vmm4 actual %lu", &pages) == 1)
      break;
  return (long)(pages * PAGE / MiB);
}

/* Print the guest's view, then ask vmm4 for the host's. */
static void moment(int n, const char *what) {
  printf("[guest] moment %d, %s\n", n, what);
  printf("[guest]   MemTotal %ld MiB, MemFree %ld MiB, balloon %ld "
         "MiB\n",
         meminfo("MemTotal:"), meminfo("MemFree:"), actual_mib());
  printf("@vmm4 moment %d\n", n);
}

/* Write one byte to every page, so each page gets memory. */
static void touch(char *p, size_t len) {
  for (size_t i = 0; i < len; i += PAGE)
    p[i] = 1;
}

static void check(int ok, const char *what) {
  printf("[guest] check: %s: %s\n", what, ok ? "ok" : "FAILED");
}

int main(void) {
  mount("proc", "/proc", "proc", 0, NULL);
  /* The archive has no /dev/console, so the kernel could not
   * give PID 1 a terminal: open the serial console ourselves. */
  mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
  int fd = open("/dev/console", O_RDWR);
  dup2(fd, 0), dup2(fd, 1), dup2(fd, 2);
  setvbuf(stdout, NULL, _IOLBF, 0);
  /* vmm4's answers arrive as console input: do not echo them. */
  struct termios tio;
  tcgetattr(0, &tio);
  tio.c_lflag &= ~ECHO;
  tcsetattr(0, TCSANOW, &tio);
  /* Sizes and mode arrive as kernel command-line options. */
  const char *m = getenv("balloondemo");
  int report = m && !strcmp(m, "report");
  size_t keep = (getenv("keep") ? atol(getenv("keep")) : 256) * MiB;
  size_t temp = (getenv("temp") ? atol(getenv("temp")) : 192) * MiB;

  moment(0, "at start");

  /* 1: two allocations, both large enough that glibc's malloc
   * takes them straight from mmap. */
  char *a = malloc(keep), *b = malloc(temp);
  printf("[guest] malloc(%zu MiB) = %p, malloc(%zu MiB) = %p\n",
         keep / MiB, (void *)a, temp / MiB, (void *)b);
  check(a && b, "both allocations succeeded");
  touch(a, keep);
  touch(b, temp);
  moment(1, "after writing both");

  /* 2: free the second; glibc returns it with munmap. */
  free(b);
  moment(2, "after free");

  /* 3: the host takes the freed memory back. */
  if (report) {
    /* Free page reporting: wait for the guest kernel's report
     * (it waits about 2 s after free blocks collect). */
    sleep(5);
    moment(3, "after free page reporting (no balloon)");
  } else {
    unsigned target = temp / PAGE;
    printf("[guest] asking the host for a balloon of %zu MiB\n",
           temp / MiB);
    printf("@vmm4 balloon %u\n", target);
    double t = now();
    while (actual_mib() * MiB / PAGE != target && now() - t < 30)
      usleep(10000);
    printf("[guest] balloon reached %ld MiB in %.2f s\n",
           actual_mib(), now() - t);
    check(actual_mib() * MiB == temp, "balloon holds the target");
    moment(3, "after the balloon inflated");
  }

  /* 4: ask for the same amount again, in a child process. */
  double t = now();
  pid_t pid = fork();
  if (pid == 0) {
    char *c = malloc(temp);
    printf("[guest] child: malloc(%zu MiB) = %p\n", temp / MiB,
           (void *)c);
    if (!c)
      _exit(1);
    touch(c, temp);
    printf("[guest] child: wrote to all %zu MiB\n", temp / MiB);
    _exit(0);
  }
  int st;
  waitpid(pid, &st, 0);
  if (WIFSIGNALED(st))
    printf("[guest] child killed by signal %d (%s) after %.2f s\n",
           WTERMSIG(st), strsignal(WTERMSIG(st)), now() - t);
  else
    printf("[guest] child exited with status %d after %.2f s\n",
           WEXITSTATUS(st), now() - t);
  check(WIFEXITED(st) && WEXITSTATUS(st) == 0,
        "the second malloc's memory was usable");
  moment(4, "after the second malloc");

  printf("[guest] done\n");
  fflush(stdout);
  sync();
  reboot(RB_AUTOBOOT); /* reboot=k: the reset stops the VM */
  return 0;
}
