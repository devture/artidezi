-- SPDX-FileCopyrightText: 2026 Slavi Pantaleev
--
-- SPDX-License-Identifier: Apache-2.0

ALTER TABLE workers ADD COLUMN waiting_for_disk INTEGER NOT NULL DEFAULT 0;
