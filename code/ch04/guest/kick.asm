; The guest of `kick`: a driver with no operating system. It sends
; N requests to a device by writing to the device's doorbell, and
; waits for the device's interrupts. Assemble with:
;   nasm -f bin -o kick.bin kick.asm
; The VMM loads these bytes at guest-physical address 0x1000 and
; starts the vCPU here in 32-bit protected mode, paging off, with
; flat segments, esp = 0x8000 and interrupts off.
bits 32
org 0x1000

SHARED   equ 0x9000       ; the mailbox, written by both sides:
IRQS     equ SHARED + 0   ;   interrupts the handler has taken
DONE     equ SHARED + 4   ;   requests the device has completed
MODE     equ SHARED + 8   ;   see below
COUNT    equ SHARED + 12  ;   how many requests to send
QUIT     equ SHARED + 16  ;   mode 3: the VMM sets it to 1
; MODE: 0 = send every request, then wait for them all;
;       1 = send one, wait for it, send the next;
;       2 = only kick, and wait for nothing;
;       3 = send nothing: sleep, waking for each interrupt.
DOORBELL equ 0xd0000      ; not RAM: a write here is a kick
IDT      equ 0x3000       ; 256 gates of 8 bytes, zero (absent)
VECTOR   equ 0x25         ; IRQ 5 arrives as vector 0x20 + 5

start:
        ; Point the gate for VECTOR at `irq` (selector 0x08,
        ; type 0x8e: present, 32-bit interrupt gate).
        mov eax, irq
        mov [IDT + VECTOR*8], ax
        mov word [IDT + VECTOR*8 + 2], 0x08
        mov word [IDT + VECTOR*8 + 4], 0x8e00
        shr eax, 16
        mov [IDT + VECTOR*8 + 6], ax
        lidt [idtr]
        ; Program KVM's 8259 PIC: IRQ n arrives as vector 0x20 + n,
        ; and every line except IRQ 5 is masked (0xdf).
        mov al, 0x11
        out 0x20, al
        mov al, 0x20
        out 0x21, al
        mov al, 0x04
        out 0x21, al
        mov al, 0x01
        out 0x21, al
        mov al, 0xdf
        out 0x21, al
        sti

        cmp dword [MODE], 3
        je idle
        mov ecx, [COUNT]
        out 0xe1, al            ; marker: the first kick follows
        mov ebx, 1              ; request number
kick:   cmp ebx, ecx
        ja sent
        mov [DOORBELL], ebx     ; the kick: one 4-byte write
        cmp dword [MODE], 1
        jne next
        mov edx, ebx            ; one at a time: wait for this one
        call sleep
next:   inc ebx
        jmp kick
sent:   out 0xe2, al            ; marker: every request is sent
        cmp dword [MODE], 2
        je finish               ; mode 2: nothing to wait for
        mov edx, ecx
        call sleep
        out 0xe3, al            ; marker: every request completed
finish: out 0xf0, al            ; marker: stop the VM
stop:   cli
        hlt
        jmp stop

; Mode 3: set DONE to 1 to tell the VMM that the handler is
; ready, then sleep in hlt. Each interrupt runs `irq`, which
; counts it, and then the loop checks QUIT and sleeps again.
idle:   mov dword [DONE], 1     ; tell the VMM: ready
        out 0xe1, al            ; marker: ready for interrupts
.loop:  cli
        cmp dword [QUIT], 0
        jne finish
        sti
        hlt
        jmp .loop

; Sleep until DONE >= edx. Interrupts are off while DONE is
; read; `sti` takes effect only after the next instruction, so
; an interrupt that arrives after the check still wakes `hlt`.
sleep:  cli
        cmp [DONE], edx
        jae .done
        sti
        hlt
        jmp sleep
.done:  sti
        ret

; The interrupt handler: count the interrupt, then tell the PIC
; that it is handled (end of interrupt) so that it can send the
; next one.
irq:    push eax
        inc dword [IRQS]
        mov al, 0x20
        out 0x20, al
        pop eax
        iret

idtr:   dw 256*8 - 1            ; the IDT's size minus 1
        dd IDT                  ; and its address
