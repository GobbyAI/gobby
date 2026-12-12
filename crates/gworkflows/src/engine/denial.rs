//! Denial reason delivery. A complete reason is delivered in full; an incomplete one only as a
//! readable, self-contained marker with a usable opaque reference; anything else is a typed
//! refusal. Nothing is fetched to complete a reason.

/// The reason a denial carries when it is delivered.
#[derive(Debug, Clone, Copy)]
pub enum DenialInput<'a> {
    Complete(&'a str),
    Incomplete {
        readable_marker: Option<&'a str>,
        opaque_reference: Option<&'a str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialDelivery {
    Complete(String),
    Omitted {
        marker: String,
        opaque_reference: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRefusal {
    /// No complete reason, and no readable marker with a usable reference to stand for it.
    ReasonUnavailable,
}

pub fn deliver_denial(input: DenialInput<'_>) -> Result<DenialDelivery, DeliveryRefusal> {
    match input {
        DenialInput::Complete(reason) => Ok(DenialDelivery::Complete(reason.to_owned())),
        DenialInput::Incomplete {
            readable_marker: Some(marker),
            opaque_reference: Some(reference),
        } if !marker.is_empty() && !reference.is_empty() => Ok(DenialDelivery::Omitted {
            marker: marker.to_owned(),
            opaque_reference: reference.to_owned(),
        }),
        DenialInput::Incomplete { .. } => Err(DeliveryRefusal::ReasonUnavailable),
    }
}
