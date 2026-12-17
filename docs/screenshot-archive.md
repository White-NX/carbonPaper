# Screenshot archive storage

CarbonPaper storage layout 5 preserves the original JPEG or PNG file bytes. Capture first publishes the usual individually encrypted image and thumbnail. The storage compaction worker then archives committed images, including existing history. While images are queued, the search bar shows how many smaller representations this session has successfully published. Pausing and unlocking retain the count. Restarting the app or switching databases starts a new count.

Compaction and incremental vacuum share a single rewrite slot. Each batch is paced by its thread CPU time, time spent in database and file I/O operations, and estimated read and write volume. Cached file and database reads also use the read allowance. An active foreground database read gets the most headroom. The worker rechecks foreground activity while it waits between batches. The write allowance includes a reserve for SQLite journal and checkpoint traffic. These allowances pace successive batches; they are not physical-disk counters or a cap on other application tasks.

| Foreground database reads | Target share of one core and of I/O service time | Read allowance | Write allowance |
| --- | ---: | ---: | ---: |
| A read is in progress | 25% | 16 MiB/s | 4 MiB/s |
| The last read finished within two seconds | 50% | 32 MiB/s | 8 MiB/s |
| No recent read | 75% | 64 MiB/s | 16 MiB/s |

## Encoding and access

The worker takes a window of up to 64 pending images. A partial window becomes eligible when it contains an image at least five minutes old. Within a window the worker visits higher IDs first. It compares independently compressed Zstandard level 3 and reversible JPEG XL with the input bytes, including the record header when comparing sizes. PNGs can use independent Zstandard. JPEG XL is tried on JPEGs up to 16 megapixels. Inputs larger than 8 MiB retain their existing representation.

For a JPEG, the worker can also try a newer independent JPEG of the same dimensions. Among at most 16 recent candidates it selects the closest original byte length. The Zstandard dictionary consists of the seven shifted views of the base JPEG bitstream followed by its original bytes. Bases are at most 1 MiB. A delta must save at least 8% over the best independent representation. Each base has at most eight live dependants. A window retains at most 16 base ciphertexts of at most 1 MiB plus the encryption envelope each, avoiding repeated file reads. Each use rechecks the base version and authorization, unwraps its key and decrypts it; plaintext and keys do not survive a rewrite cooldown.

Each rewritten file uses its screenshot's existing content key and a fresh AES-GCM nonce. Compressed records carry an encrypted header with the representation, original byte length, base ID and SHA-256 of the original bytes. Raw files retain the legacy image envelope. The target and its optional base are independently authenticated. One base lookup suffices for random access. Screenshot IDs, content hashes, logical image paths and thumbnail names continue to identify the same capture. The base ciphertext cache also checks file size, modification time and available creation time; changed or missing files invalidate it. Callers that need file bytes should use the storage image reader, which already holds the appropriate authorization.

## Removal and redaction

Soft deletion immediately hides the selected rows. Physical cleanup looks up live children through the reverse index. An entire deleted group needs no image decryption. Age-based retention typically reaches the children first because every reference points to a later capture in `(created_at, id)` order.

When children survive, cleanup decodes the base once, reconstructs each remaining child, and writes an independent Zstandard or raw representation under that child's own key. The codec work, CNG operations and image writes run outside the database mutex. Clearing references one child at a time bounds temporary disk usage and preserves completed work across interruptions. Physical deletion proceeds after the reverse index confirms that every live child has detached. A locked background cleanup keeps a necessary base encrypted and queued until silent access is available. Other eligible deletions can continue.

Redaction detaches surviving children before publishing the edited image. A failed child authentication or write leaves the old base in place and the edit uncommitted. On retry, only the remaining dependencies need work. Editing a child retires its old delta when the new image is published.

## Publication, recovery and backups

The worker round-trips a candidate before migration. It reserves a sibling filename, writes and flushes the new ciphertext, and verifies the file it wrote. A short SQLCipher transaction checks the screenshot version and the proposed base, switches `image_path` and `archive_base` together, and queues the old file for removal. A crash before the switch leaves the old image active. A crash after the switch leaves the new image active and its predecessor queued. Cleanup operates on ciphertext and can recover these files while locked.

The `screenshots.archive_base` column is null for pending migration, zero for an independent image, positive for a base ID, and negative one for a deferred retry. Separate partial indexes cover pending images and live reverse references. A failed image leaves the hot pending index and becomes eligible for retry after an hour.

Portable backups carry the active ciphertexts and dependency graph. Unpublished slots and retired predecessors are omitted. If a base is already missing, its affected live children use the existing missing-image manifest mechanism so their metadata and OCR can still be restored. Restore verifies the edges and rewraps the individual keys for the destination credentials.

Opening the database upgrades its storage layout number. CarbonPaper versions supporting layouts through 4 reject the upgraded database at their layout check.
