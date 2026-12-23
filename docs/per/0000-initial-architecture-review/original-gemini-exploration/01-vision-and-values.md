Loom: Vision & Core Values

This document articulates the strategic goals of Loom and the decision-making framework used to resolve architectural tensions.

1. The Vision

To build the simplest, most portable, end-to-end artifact system that makes the filesystem feel like a high-performance database. We believe that disk is the new RAM, and moving data should be instant, deduplicated, and declarative.

2. Core Values & Tension Resolutions
Value 1: Disk-First over Network-First

Tension: "Should we optimize for fast uploads (streaming) or fast local access (random seek)?"
Resolution: We value Local Autonomy.

Most systems (Git LFS, Docker) are designed around the transfer of artifacts. Loom is designed around the residency of artifacts.

We optimize the local chunk store layout (~/.loom/store) for instant materialization (Reflinking) and deduplication efficiency (fastcdc), even if that makes the initial network upload slightly more complex.

Manifestation: The MAP is fully functional without a network card.

Value 2: Portability over Optimization

Tension: "Should we use kernel modules (FUSE/overlayfs) to get perfect filesystem emulation?"
Resolution: We value Ubiquity.

We reject solutions that require root daemons, kernel extensions, or unstable OS features.

We accept the "Good Enough" solution (userspace Reflinks/Hardlinks) that works on a standard Fedora LTS or Windows 11 laptop, rather than the "Perfect" solution that only works on specialized Linux servers.

Manifestation: We use copy_on_write crate to abstract OS differences rather than writing custom drivers.

Value 3: Safety over Convenience

Tension: "Should we allow users to write to hardlinked files for convenience?"
Resolution: We value Integrity.

On filesystems that do not support Copy-on-Write (Ext4, standard NTFS), we face a choice: allow the user to edit a file (and corrupt the underlying store), or lock the file (and annoy the user).

We choose to Lock the File (Read-Only Hardlinks).

We believe it is better to force a user to explicitly "break" a link (via cp or loom detach) than to silently corrupt a build artifact shared across 5 projects.

Value 4: Reification over Virtualization

Tension: "Should we mount a virtual drive or write real files?"
Resolution: We value Reality.

Virtual drives (FUSE, Network Shares) have abstraction overhead and often break tools (e.g., build systems that rely on inotify or specific locking semantics).

Loom "reifies" artifacts: it puts real directory entries on the disk. To the OS and the compiler, these are normal files.

This ensures 100% compatibility with every build tool, grep, and IDE in existence.

Note: While earlier drafts explored Hybrid VFS (NFS/ProjFS), we explicitly pivot to Reification for the MAP to reduce complexity and increase compatibility.

Value 5: Declarative over Imperative

Tension: "Should users manage the store manually?"
Resolution: We value Reconstructibility.

The store is a cache. The "Source of Truth" is the Manifest.

Any state in the ~/.loom/store should be reconstructible from a remote source or a local input. We treat the store as ephemeral-but-durable optimization, not a backup system.

Value 6: Internal Innovation, External Compatibility

Tension: "Do we force the ecosystem to adopt our protocol?"
Resolution: We value Synthesis.

We build the "New World" (Merkle Trees, CAS) internally because it is superior.

However, we do not demand the world change for us immediately. When interfacing with legacy systems (e.g., standard Docker clients), we employ the Synthesizer Pattern: we dynamically generate the legacy format (tarballs) on the fly from our superior internal format.

We meet the user where they are, but store data how it should be stored.

3. The "Awesome" Bar (MAP Criteria)

For the MAP to be considered a success, it must pass the "Blink Test":

A user runs loom checkout on a 5GB directory. They blink. When they open their eyes, the directory is there.

If it takes long enough to grab coffee, we have failed.