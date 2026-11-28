MEMORY
{
  /* STM32C092xC: 256 KiB flash, 30 KiB SRAM. */
  FLASH                 : ORIGIN = 0x08006000, LENGTH = 110K
  RAM                   : ORIGIN = 0x20000000, LENGTH = 30K - 8
  BOOTLOADER_STATE      : ORIGIN = 0x08004000, LENGTH = 8K
  ACTIVE                : ORIGIN = 0x08006000, LENGTH = 110K
  DFU                   : ORIGIN = 0x08021800, LENGTH = 112K
  CONFIG                : ORIGIN = 0x0803E000, LENGTH = 8K
}

/* Embassy partitions are byte offsets within the STM32 flash bank. */
__flash_bank_base = 0x08000000;
__bootloader_state_start = ORIGIN(BOOTLOADER_STATE) - __flash_bank_base;
__bootloader_state_end = ORIGIN(BOOTLOADER_STATE) + LENGTH(BOOTLOADER_STATE) - __flash_bank_base;
__bootloader_active_start = ORIGIN(ACTIVE) - __flash_bank_base;
__bootloader_active_end = ORIGIN(ACTIVE) + LENGTH(ACTIVE) - __flash_bank_base;
__bootloader_dfu_start = ORIGIN(DFU) - __flash_bank_base;
__bootloader_dfu_end = ORIGIN(DFU) + LENGTH(DFU) - __flash_bank_base;

/* Two reset-retained words outside both stacks, .data and .bss. */
__carrier_update_cookie = ORIGIN(RAM) + LENGTH(RAM);

/* Keep the settings driver within the application-owned CONFIG partition. */
ASSERT(ORIGIN(CONFIG) == 0x0803E000 && LENGTH(CONFIG) == 8192, "settings flash geometry mismatch");
