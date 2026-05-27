//! Get data from Churchtools

use std::{collections::HashMap, sync::Arc};

use chrono::Utc;
use itertools::Itertools;
use reqwest::{Response, header};
use serde::Deserialize;
use tracing::{debug, info, trace, warn};

use crate::{Booking, InShutdown, config::Config, db::DBError};
// do not show bookings with this string in their description
pub(crate) const DO_NOT_SHOW_MAGIC_STRING: &str = "NICHT_ANZEIGEN";

#[derive(Debug, Deserialize)]
struct CTBookingsResponse {
    data: Vec<BookingsData>,
}
#[derive(Debug, Deserialize)]
struct BookingsData {
    base: BookingsDataBase,
    calculated: BookingsDataCalculated,
}

#[derive(Debug, Deserialize)]
struct BookingsDataBase {
    /// this is the bookings ID
    id: i64,
    title: String,
    resource: ResourceData,
    appointment: Option<AppointmentData>,
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResourceData {
    /// this is the resources ID
    id: i64,
}

#[derive(Debug, Deserialize)]
struct AppointmentData {
    /// this is the resources ID
    id: i64,
    #[serde(rename = "calendarId")]
    calendar_id: i64,
}

#[derive(Debug, Deserialize)]
struct BookingsDataCalculated {
    #[serde(rename = "startDate")]
    start_date: String,
    #[serde(rename = "endDate")]
    end_date: String,
}

#[derive(Debug)]
pub enum CTApiError {
    GetBookings(reqwest::Error),
    GetAppointments(reqwest::Error),
    Deserialize,
    Utf8Decode,
    ParseTime(chrono::ParseError, String),
    NoCalculatedDateTimeOnDay(i64, String),
    NoCalculatedDateTime(i64),
}
impl core::fmt::Display for CTApiError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Self::GetBookings(e) => {
                write!(f, "Cannot get bookings. reqwest Error: {e}")
            }
            Self::GetAppointments(e) => {
                write!(f, "Cannot get appointments. reqwest Error: {e}")
            }
            Self::Deserialize => {
                write!(f, "Cannot deserialize the response.")
            }
            Self::Utf8Decode => {
                write!(f, "Cannot decode the message bytes as utf-8.")
            }
            Self::ParseTime(e, s) => {
                write!(
                    f,
                    "Cannot parse a time contained in CTs response. chrono Error: {e}. response from CT: {s}."
                )
            }
            Self::NoCalculatedDateTimeOnDay(appointment, day) => {
                write!(
                    f,
                    "Appointment {appointment} has no calculated datetime on {day}."
                )
            }
            Self::NoCalculatedDateTime(appointment) => {
                write!(f, "Appointment {appointment} has no calculated datetime.")
            }
        }
    }
}
impl core::error::Error for CTApiError {}

/// Something went wrong while gathering Information from CT into the DB
#[derive(Debug)]
pub enum GatherError {
    DB(crate::db::DBError),
    CT(CTApiError),
}
impl core::fmt::Display for GatherError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            Self::DB(x) => write!(f, "DBError: {x}"),
            Self::CT(x) => write!(f, "CTApiError: {x}"),
        }
    }
}
impl core::error::Error for GatherError {}
impl From<DBError> for GatherError {
    fn from(value: DBError) -> Self {
        Self::DB(value)
    }
}
impl From<CTApiError> for GatherError {
    fn from(value: CTApiError) -> Self {
        Self::CT(value)
    }
}

/// The full struct returned from CTs /api/calendar/{id}/appointments.
#[derive(Debug, Deserialize)]
struct CTAppointmentResponse {
    data: FullAppointmentData,
}

#[derive(Debug)]
struct BookingResult {
    bookings: Vec<Booking>,
    errors: Vec<CTApiError>,
}

/// A useless intermediate level struct
#[derive(Debug, Deserialize)]
struct FullAppointmentData {
    /// A repeating appointment. Takes precedence when both `calculated_dates` and `calculated` are
    /// given.
    #[serde(rename = "calculatedDates")]
    calculated_dates: Option<HashMap<String, Timeframe>>,
    /// A single, nonrepeating appointment
    calculated: Option<Timeframe>,
}

#[derive(Debug, Deserialize)]
struct Timeframe {
    #[serde(rename = "startDate")]
    start_date: String,
    #[serde(rename = "endDate")]
    end_date: String,
}

//TODO: DEBUG To Remove later
fn debug_write_response(text: String) -> Result<(), Box<dyn std::error::Error>> {
    let json_value: serde_json::Value = serde_json::from_str(&text)?;
    let pretty_json = serde_json::to_string_pretty(&json_value)?;
    let timestamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S_%.6f");
    let filename = format!("response_{timestamp}.json");

    let mut file = std::fs::File::create(&filename)?;
    std::io::Write::write_all(&mut file, pretty_json.as_bytes())?;

    println!("Saved JSON response: {filename}");
    Ok(())
}

/// Get an appointment (Calendar-Entry) from CT by its ID
///
/// Resource bookings that are linked to a calendar entry show the time of the calendar entry, not
/// of the resource.
///
/// # INPUTS
///     `config`
///     `appointment_id`: ID of the appointment (calender entry)
///     `calendar_id`: ID of the calendar
///     `day`: YYYY-mm-dd representation of the day on which to take the date for a repeating
///     appointment
async fn api_appointment_time(
    config: &Config,
    client: &reqwest::Client,
    appointment_id: i64,
    calendar_id: i64,
    day: &str,
) -> Result<Timeframe, CTApiError> {
    let response = match client
        .get(format!(
            "https://{}/api/calendars/{}/appointments/{}",
            config.ct.host, calendar_id, appointment_id
        ))
        .send()
        .await
    {
        Ok(x) => {
            let text_res = x.text().await;
            match text_res {
                Ok(text) => {
                    let deser_res: Result<CTAppointmentResponse, _> = serde_json::from_str(&text);
                    if let Ok(y) = deser_res {
                        y
                    } else {
                        warn!("There was an error parsing the return value from CT.");
                        warn!("The complete text received was: {text}");
                        return Err(CTApiError::Deserialize);
                    }
                }
                Err(e) => {
                    warn!("There was an error reading the response from CT as utf-8: {e}");
                    return Err(CTApiError::Utf8Decode);
                }
            }
        }
        Err(e) => {
            warn!("There was a problem getting a response from CT");
            return Err(CTApiError::GetAppointments(e));
        }
    };

    //STFO: why do we remove the current day??? I don't quite understand the purpose of this?
    // -> why don't we need that value anymore?
    // => What is this value even for, why does it have a value for different days?

    if let Some(mut calculated_dates) = response.data.calculated_dates {
        calculated_dates
            .remove(day)
            .ok_or_else(|| CTApiError::NoCalculatedDateTimeOnDay(appointment_id, day.to_string()))
    } else {
        response
            .data
            .calculated
            .ok_or(CTApiError::NoCalculatedDateTime(appointment_id))
    }
}

async fn validate_booking_response(
    res: Result<Response, reqwest::Error>,
) -> Result<CTBookingsResponse, CTApiError> {
    match res {
        Ok(x) => {
            let text_res = x.text().await;
            match text_res {
                Ok(text) => {
                    let deser_res: Result<CTBookingsResponse, _> = serde_json::from_str(&text);
                    if let Ok(y) = deser_res {
                        Ok(y)
                    } else {
                        warn!("There was an error parsing the return value from CT.");
                        warn!("The complete text received was: {text}");
                        Err(CTApiError::Deserialize)
                    }
                }
                Err(e) => {
                    warn!("There was an error reading the response from CT as utf-8: {e}");
                    Err(CTApiError::Utf8Decode)
                }
            }
        }
        Err(e) => {
            warn!("There was a problem getting a response from CT");
            Err(CTApiError::GetBookings(e))
        }
    }
}

/// Bet all the relevant bookings in the given timeframe.
///
/// This is the main CT API function, the rest are helpers to this one
async fn api_pull_bookings(
    config: &Config,
    client: &reqwest::Client,
    start_date: chrono::NaiveDate,
    end_date: chrono::NaiveDate,
) -> Result<BookingResult, CTApiError> {
    let mut query_strings = config
        .rooms
        .iter()
        .map(|room_config| room_config.churchtools_id)
        .unique()
        // we now have the resource ids we care about
        // convert them to the query parameters we need
        .map(|id| ("resource_ids[]", format!("{id}")))
        .collect::<Vec<_>>();
    query_strings.push(("from", start_date.to_string()));
    query_strings.push(("to", end_date.to_string()));
    query_strings.push(("status_ids[]", "2".to_owned()));

    let responseRaw = client
        .get(format!("https://{}/api/bookings", config.ct.host))
        .query(&query_strings)
        .send()
        .await;

    let response = validate_booking_response(responseRaw).await?;

    let results = futures::future::join_all(
        response
            .data
            .into_iter()
            // ignore bookings that are forced no-show
            .filter(|x: &BookingsData| {
                !x.base
                    .note
                    .as_ref()
                    .is_some_and(|note| note.contains(DO_NOT_SHOW_MAGIC_STRING))
            })
            .map(|x: BookingsData| async move {
                // potentially change the start/end date to those of a calendar appointment if this
                // resource bookings was created from a calendar appointment
                let (start_date, end_date) = if let Some(AppointmentData {
                    id: appointment_id,
                    calendar_id,
                }) = x.base.appointment
                {
                    let start_day = x
                        .calculated
                        .start_date
                        .split('T')
                        .next()
                        .expect("Split always has a first element");
                    let calendar_appointment = api_appointment_time(
                        config,
                        client,
                        appointment_id,
                        calendar_id,
                        start_day,
                    )
                    .await?;

                    (
                        calendar_appointment.start_date,
                        calendar_appointment.end_date,
                    )
                } else {
                    (x.calculated.start_date, x.calculated.end_date)
                };

                Ok::<Booking, CTApiError>(Booking {
                    title: x.base.title,
                    booking_id: x.base.id,
                    resource_id: x.base.resource.id,
                    start_time: chrono::DateTime::parse_from_rfc3339(&start_date)
                        // time can be Datetime or Date. Set datetime == start of day on all-day
                        // events
                        .or_else(|e| {
                            if chrono::format::ParseErrorKind::TooShort == e.kind() {
                                let naive =
                                    chrono::NaiveDate::parse_from_str(&start_date, "%Y-%m-%d")?;
                                Ok(chrono::DateTime::from_naive_utc_and_offset(
                                    chrono::NaiveDateTime::new(
                                        naive,
                                        chrono::NaiveTime::from_hms_opt(0, 0, 0)
                                            .expect("statically good time"),
                                    ),
                                    chrono::FixedOffset::east_opt(0)
                                        .expect("statically good offset"),
                                ))
                            } else {
                                Err(e)
                            }
                        })
                        .map_err(|e| CTApiError::ParseTime(e, start_date))?
                        // we get the date from CT with an unknown offset, and need to cast to UTC
                        // (actually, CT seems to always return UTC, but this is not part of a stably documented API)
                        .into(),
                    end_time: chrono::DateTime::parse_from_rfc3339(&end_date)
                        // time can be Datetime or Date. Set datetime == end of day on all-day
                        // events
                        .or_else(|e| {
                            if chrono::format::ParseErrorKind::TooShort == e.kind() {
                                let naive =
                                    chrono::NaiveDate::parse_from_str(&end_date, "%Y-%m-%d")?;
                                Ok(chrono::DateTime::from_naive_utc_and_offset(
                                    chrono::NaiveDateTime::new(
                                        naive,
                                        chrono::NaiveTime::from_hms_opt(23, 59, 59)
                                            .expect("statically good time"),
                                    ),
                                    chrono::FixedOffset::east_opt(0)
                                        .expect("statically good offset"),
                                ))
                            } else {
                                Err(e)
                            }
                        })
                        .map_err(|e| CTApiError::ParseTime(e, end_date))?
                        .into(),
                })
            }),
    )
    .await;

    // collect failed & successfull results into two groups
    let (oks, failures): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
    let bookings = oks.into_iter().map(Result::unwrap).collect();
    let errors = failures.into_iter().map(Result::unwrap_err).collect();
    let result = BookingResult { bookings, errors };

    Ok(result)
}

async fn get_bookings_into_db(
    config: Arc<Config>,
    client: &reqwest::Client,
) -> Result<(), GatherError> {
    let start = Utc::now().naive_utc().into();
    let end = start + chrono::TimeDelta::days(1);
    // get bookings from CT
    let bookingResult = api_pull_bookings(&config, client, start, end).await?;

    for err in bookingResult.errors {
        warn!("{err}");
    }

    // get bookings from db
    let bookings_from_db = crate::db::get_bookings_in_timeframe(
        &config.db,
        start.and_time(chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("statically good time")),
        end.and_time(chrono::NaiveTime::from_hms_opt(23, 59, 59).expect("statically good time")),
    )
    .await?;

    // compare the two sources
    // add new bookings
    trace!("in db: {bookings_from_db:?}");
    trace!("in ct: {:?}", bookingResult.bookings);
    let new_bookings = bookingResult.bookings.iter().filter(|b| {
        !bookings_from_db
            .iter()
            .any(|x| x.booking_id == b.booking_id)
    });
    trace!(
        "Adding these bookings: {:?}",
        new_bookings.clone().collect::<Vec<_>>()
    );
    crate::db::insert_bookings(&config.db, new_bookings).await?;

    // remove bookings no longer present in ct
    let deprecated_bookings = bookings_from_db
        .iter()
        .map(|b| b.booking_id)
        .filter(|&id| !bookingResult.bookings.iter().any(|x| x.booking_id == id));
    crate::db::delete_bookings(&config.db, deprecated_bookings).await?;

    // Update bookings that have changed times in CT
    let changed_bookings = bookingResult.bookings.iter().filter(|b| {
        bookings_from_db
            .iter()
            .any(|x| x.booking_id == b.booking_id && x != *b)
    });
    crate::db::update_bookings(&config.db, changed_bookings).await?;
    Ok(())
}

/// Create a Client with cookie store that sends the correct auth header each time
///
/// CT will honor the session cookie, and relogin when the cookie is stable because the correct
/// auth header is also sent.
fn create_client(config: &Config) -> Result<reqwest::Client, reqwest::Error> {
    let mut headers = header::HeaderMap::new();
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static("application/json"),
    );
    let mut auth_value = header::HeaderValue::from_str(&format!("Login {}", config.ct.login_token))
        .expect("statically good header");
    auth_value.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, auth_value);
    reqwest::Client::builder()
        .cookie_store(true)
        .default_headers(headers)
        .use_rustls_tls()
        .build()
}

/// Continuously pull Data from CT into the DB
pub async fn keep_db_up_to_date(
    config: Arc<Config>,
    mut watcher: tokio::sync::watch::Receiver<InShutdown>,
    shutdown_tx: tokio::sync::watch::Sender<InShutdown>,
) {
    info!("Starting CT -> DB Sync task");
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(
        config.ct.ct_pull_frequency,
    ));
    interval.tick().await;

    let client = match create_client(&config) {
        Ok(x) => x,
        Err(e) => {
            tracing::error!("Unable to create reqwest client: {e}");
            shutdown_tx.send_replace(InShutdown::Yes);
            return;
        }
    };

    loop {
        debug!("Gatherer starting new run.");
        // get new data
        let ct_to_db_res = get_bookings_into_db(config.clone(), &client).await;
        match ct_to_db_res {
            Ok(()) => debug!("Successfully updated db."),
            Err(e) => {
                warn!("Failed to update db from CT. Error encountered: {e}");
            }
        }
        // prune old entries in db
        let db_prune_res = crate::db::prune_old_bookings(&config.db).await;
        match db_prune_res {
            Ok(x) => match x {
                0 => debug!("Successfully pruned db. Removed {x} old bookings."),
                y => info!("Successfully pruned db. Removed {y} old bookings."),
            },
            Err(e) => {
                warn!("Failed to prune db. Error encountered: {e}");
            }
        }
        // stop on cancellation or continue after the next tick
        tokio::select! {
            _ = watcher.changed() => {
                debug!("Shutting down data gatherer now.");
                return;
            }
            _ = interval.tick() => {}
        }
    }
}
