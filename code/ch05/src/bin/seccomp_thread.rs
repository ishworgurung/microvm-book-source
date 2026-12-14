// seccomp_thread: a seccomp filter on one thread, the way
// Firecracker gives each of its threads its own filter.
//
//   seccomp_thread          denied calls fail with EPERM
//   seccomp_thread kill     a denied call kills the process
//
// A "vcpu" thread installs a filter that allows only the few
// system calls it needs. It then tries to open a file, which
// a vCPU thread never has to do. The main thread has no
// filter, so the same open works there. Chapter 5 explains
// the output.

use seccompiler::{
    apply_filter, BpfProgram, SeccompAction, SeccompFilter,
    TargetArch,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::thread;

const FILE: &str = "/etc/hostname";

// The system calls this thread may make. Firecracker's lists
// also check arguments, such as which ioctl is asked.
fn allowed() -> Vec<i64> {
    vec![
        libc::SYS_write, // println!
        libc::SYS_futex, // waits on a contended lock
        libc::SYS_mmap,  // the allocator
        libc::SYS_munmap,
        libc::SYS_madvise,
        libc::SYS_mprotect,
        libc::SYS_brk,
        libc::SYS_sigaltstack, // thread exit
        libc::SYS_rt_sigprocmask,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ]
}

fn vcpu_filter(kill: bool) -> BpfProgram {
    // One rule per allowed system call. An empty rule list
    // means "allow this call with any arguments".
    let rules: BTreeMap<i64, Vec<_>> =
        allowed().into_iter().map(|nr| (nr, vec![])).collect();
    // What happens to a call that is not on the list: kill
    // the whole process, or make the call fail with EPERM.
    let mismatch = if kill {
        SeccompAction::KillProcess
    } else {
        SeccompAction::Errno(libc::EPERM as u32)
    };
    let filter = SeccompFilter::new(
        // Which calls are on the list, by number.
        rules,
        // What happens to a call that matches no rule.
        mismatch,
        // What happens to a call that matches a rule.
        SeccompAction::Allow,
        // The architecture whose system-call numbers the
        // rules use. The filter first checks it and kills
        // the process for a call made under another one.
        TargetArch::x86_64,
    )
    .expect("valid filter");
    // Turn the rules into classic BPF instructions, the form
    // in which seccomp(2) accepts a filter.
    BpfProgram::try_from(filter).expect("compiles to BPF")
}

fn try_open(who: &str) {
    match File::open(FILE) {
        Ok(_) => println!("{who}: open {FILE}: ok"),
        Err(e) => println!("{who}: open {FILE}: {e}"),
    }
}

fn main() {
    let kill = std::env::args().nth(1).as_deref() == Some("kill");
    // Compile the filter once, before the thread starts, as
    // Firecracker compiles its filters ahead of time. The
    // thread then only installs the finished program.
    let prog = vcpu_filter(kill);

    let vcpu = thread::Builder::new()
        .name("vcpu0".into())
        .spawn(move || {
            // Install the filter on this thread only. The main
            // thread keeps running without one.
            apply_filter(&prog).expect("install filter");
            let n = prog.len();
            println!("vcpu0: filter on, {n} BPF instructions");
            try_open("vcpu0");
        })
        .expect("spawn");
    vcpu.join().expect("vcpu thread");

    // The main thread installed no filter.
    try_open("main ");
}
