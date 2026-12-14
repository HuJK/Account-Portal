//! Profile fields shared by the portal page, the registration form and the sheet import
//! (DESIGN §2.6).

/// Contact fields kept in `users.extra`. The user may edit them; the registration form and
/// the roster sheet fill them. Other keys may exist in `extra`; these are the ones every
/// client knows by name.
pub const CONTACT_KEYS: [&str; 5] = [
    "line_id",
    "line_display_name",
    "facebook_id",
    "telegram_id",
    "whatsapp_id",
];

/// Keys of `users.admin_extra` (team admin and above) the import and registration write.
pub const ADMIN_NOTE: &str = "note";
/// When the person filled the form: the sheet's timestamp column, or the time of the
/// registration request.
pub const ADMIN_SUBMITTED_AT: &str = "submitted_at";
