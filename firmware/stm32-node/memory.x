/* The two pages for the boot prefix (src/identity.rs) lie past the region:
   slot B at 0x0801F400 and slot A at 0x0801FC00. */
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 125K
  RAM : ORIGIN = 0x20000000, LENGTH = 20K
}
