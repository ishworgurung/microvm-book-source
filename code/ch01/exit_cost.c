/*
 * exit_cost.c - what does one VM exit cost? (Listing 1.6)
 *
 * A complete VMM in C that talks to /dev/kvm directly. It runs three tiny
 * guests in 16-bit real mode. Each executes one instruction 100,000 times
 * in a loop and then halts:
 *
 *   OUT     writes a byte to I/O port 0x3f8, a serial port. KVM has no
 *           device there, so every OUT returns from KVM_RUN to this
 *           program: a heavy exit.
 *   CPUID   always causes a VM exit, and KVM answers it inside the
 *           kernel: a light exit. This program never sees it.
 *   VMCALL  a hypercall. KVM answers it inside the kernel too (with
 *           "no such hypercall"), so it is also a light exit.
 *
 * The VMM times each guest from its first KVM_RUN to its HLT, takes the
 * best of five runs and divides by the number of iterations. It also
 * counts the exits that reached it, which shows the heavy/light split.
 *
 * If you are new to this, four ideas carry the whole program:
 *
 *   - A file descriptor (fd) is a small integer the kernel hands back
 *     when you open something. Later calls name the object by its fd.
 *   - ioctl(fd, COMMAND, arg) sends a command to whatever the fd refers
 *     to. KVM has no other API: every step below is one ioctl.
 *   - KVM gives you three kinds of fd: /dev/kvm itself (the whole
 *     system), a VM (its memory), and a vCPU (one virtual processor and
 *     its registers). Each is created from the one before.
 *   - KVM_RUN on a vCPU fd runs the guest on the real CPU. The call
 *     blocks while the guest runs, and returns only when the guest does
 *     something KVM cannot finish by itself: the heavy exit.
 *
 * Needs read/write access to /dev/kvm. Run it on bare metal: inside a
 * cloud VM each exit is a nested exit and costs far more.
 *
 * Build and run:  cc -O2 -o exit_cost exit_cost.c && ./exit_cost
 */
#include <err.h>        /* err(), errx(): print a message and exit */
#include <fcntl.h>      /* open() */
#include <linux/kvm.h>  /* KVM's ioctl numbers and structures */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>  /* ioctl() */
#include <sys/mman.h>   /* mmap(): map memory into this process */
#include <time.h>       /* clock_gettime() */

#define ITERATIONS 100000 /* times each guest runs its instruction */
#define RUNS 5 /* the fastest run is kept: the least disturbed one */
#define MEM_SIZE 0x10000 /* 64 KiB of guest memory, at address 0 */
#define CODE_ADDR 0x1000 /* where each guest's code is copied */
#define SERIAL_PORT 0x3f8 /* COM1, the port the OUT guest writes */

/* A guest's length: its bytes, without the string's closing NUL. */
#define CODE_LEN(guest) (sizeof(guest) - 1)

/*
 * The guests, as 16-bit real-mode machine code: one string literal per
 * instruction, which C joins into a single array. The CPU runs these
 * bytes directly. There is no assembler step.
 *
 * Real mode is the 16-bit mode every x86 CPU starts in. It has no page
 * tables and no protection, which keeps a test guest this small.
 *
 * ESI holds the loop count on entry (see reset_vcpu). "dec esi"
 * subtracts 1 and sets the CPU's zero flag when ESI reaches 0, and
 * "jnz" (jump if not zero) jumps back until it does. The 0x66 prefix
 * makes an instruction use 32-bit registers (EAX, ESI) in 16-bit mode.
 * A jnz offset counts from the end of the jnz: 0xfb is -5, 0xf7 is -9,
 * 0xf6 is -10.
 *
 * OUT writes AL to the I/O port in DX. x86 has a separate address space
 * of 65,536 I/O ports, reached only with IN and OUT, where old PC
 * devices such as the serial port live. CPUID asks the CPU for leaf
 * EAX = 0 (its vendor name). VMCALL asks the hypervisor for service
 * number EAX = 0, which does not exist, so KVM just returns an error
 * code in EAX. HLT stops the CPU until an interrupt; here it ends the
 * test, because KVM_RUN returns with KVM_EXIT_HLT.
 */
/* clang-format off */
static const uint8_t guest_out[] =
	/* bytes */     /* off label insn   operands  note          */
	"\xba\xf8\x03"  /* 00        mov    dx, 0x3f8 port to write */
	"\xee"          /* 03  loop: out    dx, al    heavy exit    */
	"\x66\x4e"      /* 04        dec    esi       count down    */
	"\x75\xfb"      /* 06        jnz    loop      back to 03    */
	"\xf4";         /* 08        hlt              KVM_EXIT_HLT  */
/* clang-format on */

/* clang-format off */
static const uint8_t guest_cpuid[] =
	/* bytes */     /* off label insn   operands  note          */
	"\x66\x31\xc0"  /* 00  loop: xor    eax, eax  leaf 0        */
	"\x0f\xa2"      /* 03        cpuid            light exit    */
	"\x66\x4e"      /* 05        dec    esi       count down    */
	"\x75\xf7"      /* 07        jnz    loop      back to 00    */
	"\xf4";         /* 09        hlt              KVM_EXIT_HLT  */
/* clang-format on */

/* clang-format off */
static const uint8_t guest_vmcall[] =
	/* bytes */     /* off label insn   operands  note          */
	"\x66\x31\xc0"  /* 00  loop: xor    eax, eax  hypercall 0   */
	"\x0f\x01\xc1"  /* 03        vmcall           light exit    */
	"\x66\x4e"      /* 06        dec    esi       count down    */
	"\x75\xf6"      /* 08        jnz    loop      back to 00    */
	"\xf4";         /* 0a        hlt              KVM_EXIT_HLT  */
/* clang-format on */

/*
 * The VM's one vCPU, the kvm_run area it shares with KVM, and its RAM.
 * guest_mem is ordinary memory in this process. The guest sees the same
 * bytes as its "physical" memory, starting at guest address 0.
 */
static int vcpu_fd;
static struct kvm_run *run;
static uint8_t *guest_mem;

/*
 * The current time in nanoseconds. CLOCK_MONOTONIC never jumps when
 * the wall-clock time is changed, so it is the right clock for timing.
 */
static double now_ns(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double)ts.tv_sec * 1e9 + (double)ts.tv_nsec;
}

/* Put the vCPU at the start of the guest code, in real mode. */
static void reset_vcpu(void)
{
	/*
	 * kvm_regs holds the general-purpose registers. RIP is the
	 * instruction pointer: the address of the next instruction.
	 * RFLAGS is the flags register. 0x2 leaves the interrupt flag (bit
	 * 9) at 0, so the guest takes no interrupts.
	 */
	struct kvm_sregs sregs;
	struct kvm_regs regs = {
		.rip = CODE_ADDR,
		.rflags = 0x2, /* bit 1 is reserved and must be 1 */
		.rsi = ITERATIONS, /* the guest's loop count */
	};

	/*
	 * kvm_sregs holds the "special" registers: segment registers,
	 * control registers and so on. A new vCPU starts in real mode, as
	 * a real CPU does at power-on. In real mode the CPU finds the next
	 * instruction at CS.base + IP. At reset CS.base points near the top
	 * of the 4 GiB space, where a PC's firmware lives. Setting it to 0
	 * makes RIP an ordinary address in guest memory. CS is the only
	 * register that needs changing.
	 */
	if (ioctl(vcpu_fd, KVM_GET_SREGS, &sregs) < 0)
		err(1, "KVM_GET_SREGS");
	sregs.cs.base = 0;
	sregs.cs.selector = 0; /* in real mode, base = selector * 16 */
	if (ioctl(vcpu_fd, KVM_SET_SREGS, &sregs) < 0)
		err(1, "KVM_SET_SREGS");

	if (ioctl(vcpu_fd, KVM_SET_REGS, &regs) < 0)
		err(1, "KVM_SET_REGS");
}

/*
 * Run the guest until it halts. Returns the elapsed time in ns and
 * stores the number of exits that came back to this program.
 *
 * This loop is the run loop that every VMM is built around: enter the
 * guest, wait for an exit, handle it, enter again.
 */
static double run_once(long *user_exits)
{
	long exits = 0;
	double start = now_ns();

	for (;;) {
		/*
		 * VM entry. The guest now runs natively on this CPU. Light
		 * exits (CPUID, VMCALL) are handled inside KVM, which then
		 * re-enters the guest without ever returning here.
		 */
		if (ioctl(vcpu_fd, KVM_RUN, 0) < 0)
			err(1, "KVM_RUN");

		/* KVM_RUN returned: a heavy exit. kvm_run says why. */
		if (run->exit_reason == KVM_EXIT_HLT)
			break;

		/*
		 * The OUT guest wrote a byte to its serial port. A real VMM
		 * would hand the byte to an emulated serial device, which
		 * would print it. Here the "device" counts the byte and
		 * drops it, and the loop goes round to re-enter the guest.
		 */
		if (run->exit_reason == KVM_EXIT_IO &&
		    run->io.direction == KVM_EXIT_IO_OUT &&
		    run->io.port == SERIAL_PORT) {
			exits++;
			continue;
		}

		errx(1, "unexpected exit reason %u", run->exit_reason);
	}

	*user_exits = exits;
	return now_ns() - start;
}

/*
 * Time one guest. Returns ns per iteration, best of RUNS runs. Taking
 * the best run filters out runs that the host disturbed, for example
 * by moving this thread to another CPU in the middle.
 */
static double bench(const uint8_t *code, size_t len, long *user_exits)
{
	double best = 1e30;

	for (int i = 0; i < RUNS; i++) {
		/* Writing to guest_mem writes straight into guest RAM. */
		memcpy(guest_mem + CODE_ADDR, code, len);
		reset_vcpu();

		double ns = run_once(user_exits) / ITERATIONS;
		if (ns < best)
			best = ns;
	}
	return best;
}

/* Create a VM with MEM_SIZE bytes of RAM and one vCPU. */
static void create_vm(void)
{
	/* Step 1: open KVM itself. This fd stands for the whole system. */
	int kvm_fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
	if (kvm_fd < 0)
		err(1, "cannot open /dev/kvm (is KVM loaded, and can you "
		       "read and write it?)");
	if (ioctl(kvm_fd, KVM_GET_API_VERSION, 0) != KVM_API_VERSION)
		errx(1, "unexpected KVM API version");

	/* Step 2: create a VM. It has no memory and no vCPUs yet. */
	int vm_fd = ioctl(kvm_fd, KVM_CREATE_VM, 0);
	if (vm_fd < 0)
		err(1, "KVM_CREATE_VM");

	/*
	 * Older Intel CPUs cannot run real-mode code directly in a VM
	 * (newer ones have a feature called "unrestricted guest"). KVM
	 * then fakes real mode with help from a task-state segment (TSS),
	 * a CPU structure that needs three pages of guest address space.
	 * This address is far above our 64 KiB of RAM, so it gets in no
	 * one's way. On other CPUs the call is harmless.
	 */
	if (ioctl(vm_fd, KVM_SET_TSS_ADDR, 0xfffbd000UL) < 0)
		err(1, "KVM_SET_TSS_ADDR");

	/*
	 * Step 3: give the VM memory. mmap() with MAP_ANONYMOUS asks the
	 * kernel for fresh, zeroed memory that belongs to no file. This
	 * is ordinary memory in this process.
	 */
	guest_mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE,
			 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (guest_mem == MAP_FAILED)
		err(1, "mmap guest memory");

	/*
	 * A memory slot tells KVM: "guest physical addresses 0 to
	 * MEM_SIZE are these bytes of my process". KVM fills in the EPT
	 * (the hardware's guest-to-host translation) from this, a page at
	 * a time, the first time the guest touches each page.
	 */
	struct kvm_userspace_memory_region region = {
		.slot = 0,
		.guest_phys_addr = 0,
		.memory_size = MEM_SIZE,
		.userspace_addr = (uintptr_t)guest_mem,
	};
	if (ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region) < 0)
		err(1, "KVM_SET_USER_MEMORY_REGION");

	/* Step 4: create vCPU 0. KVM sets up its VMCS (VMCB on AMD). */
	vcpu_fd = ioctl(vm_fd, KVM_CREATE_VCPU, 0);
	if (vcpu_fd < 0)
		err(1, "KVM_CREATE_VCPU");

	/*
	 * Step 5: map the vCPU's kvm_run area. It is a page of memory
	 * shared between KVM and this process. When KVM_RUN returns, KVM
	 * has written the exit reason and its details (the port, the
	 * data) there, so reading them costs no further system call.
	 */
	int run_size = ioctl(kvm_fd, KVM_GET_VCPU_MMAP_SIZE, 0);
	if (run_size < 0)
		err(1, "KVM_GET_VCPU_MMAP_SIZE");
	run = mmap(NULL, run_size, PROT_READ | PROT_WRITE, MAP_SHARED,
		   vcpu_fd, 0);
	if (run == MAP_FAILED)
		err(1, "mmap kvm_run");
}

static void report(const char *insn, const char *kind, double ns)
{
	/* Columns as printed in Listing 1.6. */
	printf("bench %-6s%-36s%4.0f ns/iter\n", insn, kind, ns);
}

int main(void)
{
	long out_exits, cpuid_exits, vmcall_exits;

	create_vm();

	/* One VM and one vCPU serve all three guests, one after another. */
	double out = bench(guest_out, CODE_LEN(guest_out), &out_exits);
	double cpuid = bench(guest_cpuid, CODE_LEN(guest_cpuid), &cpuid_exits);
	double vmcall = bench(guest_vmcall, CODE_LEN(guest_vmcall),
			      &vmcall_exits);

	printf("%d iterations of each instruction, best of %d runs\n",
	       ITERATIONS, RUNS);
	report("OUT", "(heavy exit: returns to userspace)", out);
	report("CPUID", "(light exit: handled in kernel)", cpuid);
	report("VMCALL", "(light exit: handled in kernel)", vmcall);

	/*
	 * The proof of heavy against light: every OUT came back to this
	 * program, and no CPUID or VMCALL did, although all three exited.
	 */
	printf("exits that reached this program, per run: "
	       "OUT %ld, CPUID %ld, VMCALL %ld\n",
	       out_exits, cpuid_exits, vmcall_exits);
	return 0;
}
