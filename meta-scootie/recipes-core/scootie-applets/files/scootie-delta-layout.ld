/* Trailing output sections supplied to the target BFD linker via -T.
 *
 * The section-ordering file (scootie-delta-layout.py) routes applet and
 * generated-UI sections here, after every stable output section. Each section
 * is page aligned so -z separate-code gives it its own PT_LOAD; applet size
 * changes can then never move the stable text, rodata, exidx or data.
 */
SECTIONS {
  .text.applet ALIGN(0x1000) : { *(.text.applet) }
  .rodata.applet ALIGN(0x1000) : { *(.rodata.applet) }
  .ARM.extab.applet ALIGN(0x1000) : { *(.ARM.extab.applet) }
  .ARM.exidx.applet ALIGN(0x1000) : { *(.ARM.exidx.applet) }
  .data.rel.ro.applet ALIGN(0x1000) : { *(.data.rel.ro.applet) }
  .data.applet ALIGN(0x1000) : { *(.data.applet) }
  .bss.applet ALIGN(0x1000) : { *(.bss.applet) }
} INSERT AFTER .bss;
