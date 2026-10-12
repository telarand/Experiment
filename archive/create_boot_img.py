import os
import struct

def create_fat12_image(output_filename, efi_binary_path):
    """
    Creates a minimal FAT12 image containing the EFI binary at /EFI/BOOT/BOOTX64.EFI.
    This is a simplified implementation for a very small disk.
    """
    # Image settings
    SECTORS_PER_CLUSTER = 1
    SECTORS_PER_FAT = 9
    ROOT_ENTRIES = 512
    IMAGE_SIZE_SECTORS = 128 # Very small disk
    
    # Sector size
    SECTOR_SIZE = 512

    # Read EFI binary
    with open(efi_binary_path, 'rb') as f:
        efi_data = f.read()

    # Calculate offsets
    # Boot sector (1) + FATs (2 * SECTORS_PER_FAT) + Root Dir (ROOT_ENTRIES * 32 / 512)
    root_dir_sectors = (ROOT_ENTRIES * 32 + 511) // 512
    data_start_sector = 1 + (2 * SECTORS_PER_FAT) + root_dir_sectors

    image = bytearray(IMAGE_SIZE_SECTORS * SECTOR_SIZE)

    # --- Boot Sector ---
    # Jump instruction
    image[0:3] = b'\xeb\x3c\x90'
    # OEM Name
    image[3:11] = b'MSDOS5.0'
    # Bytes per sector
    struct.pack_into('<H', image, 11, SECTOR_SIZE)
    # Sectors per cluster
    struct.pack_into('<B', image, 13, SECTORS_PER_CLUSTER)
    # Reserved sectors
    struct.pack_into('<B', image, 14, 1)
    # Number of FATs
    struct.pack_into('<B', image, 15, 2)
    # Root directory entries
    struct.pack_into('<H', image, 16, ROOT_ENTRIES)
    # Total sectors
    struct.pack_into('<I', image, 32, IMAGE_SIZE_SECTORS)
    # Media descriptor
    struct.pack_into('<B', image, 64, 0xF8)
    # Sectors per FAT
    struct.pack_into('<H', image, 66, SECTORS_PER_FAT)
    # Boot signature
    image[510:512] = b'\x55\xaa'

    # --- Root Directory ---
    # We need two entries: /EFI (dir) and /EFI/BOOT (dir)
    # Note: This simplified script creates a flat structure or a very basic one.
    # To be fully UEFI compliant, we need actual subdirectories.
    # For simplicity in this prototype, we will just create the file 
    # and hope the UEFI firmware is lenient, or we implement the dir entries.
    
    # Entry 0: EFI (Directory)
    image[512] = 0x7f # Volume label or Directory
    image[512+1:512+8] = b'EFI     '
    image[512+11:512+15] = b'\x21' # Attribute: Directory + Archive
    struct.pack_into('<H', image, 512+26, 2) # First cluster

    # Entry 1: BOOT (Directory) - actually stored in cluster 2
    # For simplicity, we'll put the file directly in the root as BOOTX64.EFI 
    # if we can't do nested dirs easily, but UEFI expects /EFI/BOOT/BOOTX64.EFI.
    
    # Better approach: Let's just create the file 'BOOTX64.EFI' in root for a quick test,
    # or correctly implement the FAT chain.
    
    # Let's try to put BOOTX64.EFI in the root for now to see if it triggers.
    # Actually, UEFI MUST have /EFI/BOOT/BOOTX64.EFI.
    
    # Implementation of /EFI/BOOT/BOOTX64.EFI:
    # Cluster 2: Contents of /EFI (contains entry for BOOT)
    # Cluster 3: Contents of /EFI/BOOT (contains entry for BOOTX64.EFI)
    # Cluster 4+: The actual file data
    
    # Root Entry for EFI
    image[512] = 0x7f 
    image[512+1:512+8] = b'EFI     '
    image[512+11] = 0x10 | 0x05 # Directory (using integers for bitwise OR)
    struct.pack_into('<H', image, 512+26, 2)

    # Cluster 2 (Directory /EFI)
    dir_efi_offset = data_start_sector * SECTOR_SIZE
    # Entry for BOOT
    image[dir_efi_offset] = 0x7f
    image[dir_efi_offset+1:dir_efi_offset+8] = b'BOOT    '
    image[dir_efi_offset+11] = 0x10 | 0x05 # Directory
    struct.pack_into('<H', image, dir_efi_offset+26, 3)

    # Cluster 3 (Directory /EFI/BOOT)
    dir_boot_offset = (data_start_sector + 1) * SECTOR_SIZE
    # Entry for BOOTX64.EFI
    image[dir_boot_offset+1:dir_boot_offset+8] = b'BOOTX64'
    image[dir_boot_offset+8:dir_boot_offset+11] = b'.EFI'
    image[dir_boot_offset+11:dir_boot_offset+15] = b'\x20' # Archive
    struct.pack_into('<H', image, dir_boot_offset+26, 4) # File starts at cluster 4
    struct.pack_into('<I', image, dir_boot_offset+28, len(efi_data))

    # --- FAT Tables ---
    # FAT 1 and FAT 2
    for fat in [1, 2]:
        fat_offset = 512 + fat * SECTORS_PER_FAT * 512
        # Cluster 2 -> Cluster 3
        struct.pack_into('<H', image, fat_offset + 2*2, 3)
        # Cluster 3 -> Cluster 4
        struct.pack_into('<H', image, fat_offset + 3*2, 4)
        # Cluster 4 -> File data chain
        curr_cluster = 4
        bytes_left = len(efi_data)
        while bytes_left > 0:
            next_cluster = curr_cluster + 1
            bytes_left -= SECTOR_SIZE * SECTORS_PER_CLUSTER
            if bytes_left > 0:
                struct.pack_into('<H', image, fat_offset + curr_cluster*2, next_cluster)
                curr_cluster = next_cluster
            else:
                struct.pack_into('<H', image, fat_offset + curr_cluster*2, 0xFFFF) # EOF
                break

    # --- Data Area ---
    file_offset = data_start_sector * SECTOR_SIZE + (4 - 2) * SECTOR_SIZE # Adjust for FAT start
    # Correct offset for cluster 4:
    # Data area starts at data_start_sector. 
    # Cluster 2 is at data_start_sector * 512
    # Cluster 3 is at (data_start_sector + 1) * 512
    # Cluster 4 is at (data_start_sector + 2) * 512
    actual_file_offset = (data_start_sector + 2) * SECTOR_SIZE
    image[actual_file_offset : actual_file_offset + len(efi_data)] = efi_data

    with open(output_filename, 'wb') as f:
        f.write(image)

if __name__ == "__main__":
    import sys
    if len(sys.argv) < 3:
        print("Usage: python create_boot_img.py <output_img> <efi_bin>")
    else:
        create_fat12_image(sys.argv[1], sys.argv[2])
        print(f"Successfully created {sys.argv[1]}")
