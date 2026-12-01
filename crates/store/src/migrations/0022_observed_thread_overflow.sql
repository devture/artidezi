-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
-- SPDX-License-Identifier: Apache-2.0

-- Whether an observed thread dropped its replies (`replies_overflow` in its data), so that
-- counting such threads does not parse every thread's data.
ALTER TABLE observed_threads ADD COLUMN replies_overflow INTEGER NOT NULL DEFAULT 0;
UPDATE observed_threads SET replies_overflow = 1
    WHERE json_extract(data, '$.replies_overflow') = 1;
