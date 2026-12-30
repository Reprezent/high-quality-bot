use anyhow::{Context, Result, bail};
use reqwest::Client;
use std::time::Duration;

const LIGHTSTREAMER_URL: &str = "https://push.lightstreamer.com/lightstreamer";
const LIGHTSTREAMER_ADAPTER_SET: &str = "ISSLIVE";
const LIGHTSTREAMER_CLIENT_ID: &str = "mgQkwtwdysogQz2BJ4Ji%20kOj2Bg";
const SIGNAL_OK_STATUS_CLASS: &str = "24";

const URINE_TANK_ITEM: &str = "NODE3000005";
const URINE_TANK_FIELD: &str = "Value";
const URINE_PROCESSOR_ITEM: &str = "NODE3000004";
const URINE_PROCESSOR_FIELD: &str = "Value";
const WASTE_WATER_ITEM: &str = "NODE3000008";
const WASTE_WATER_FIELD: &str = "Value";
const CLEAN_WATER_ITEM: &str = "NODE3000009";
const CLEAN_WATER_FIELD: &str = "Value";
const SIGNAL_STATUS_ITEM: &str = "TIME_000001";
const SIGNAL_STATUS_FIELD: &str = "Status.Class";

#[derive(Debug, Clone, PartialEq)]
pub struct IssUrineTelemetry {
    pub tank_percentage: f64,
    pub waste_water_percentage: f64,
    pub clean_water_percentage: f64,
    pub processor_status: String,
    pub signal_acquired: bool,
}

/// Returns `None` when the feed accepts a subscription but provides no reading.
pub async fn fetch_iss_urine_telemetry() -> Result<Option<IssUrineTelemetry>> {
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build telemetry HTTP client")?;

    let readings = [
        (URINE_TANK_ITEM, URINE_TANK_FIELD),
        (URINE_PROCESSOR_ITEM, URINE_PROCESSOR_FIELD),
        (WASTE_WATER_ITEM, WASTE_WATER_FIELD),
        (CLEAN_WATER_ITEM, CLEAN_WATER_FIELD),
        (SIGNAL_STATUS_ITEM, SIGNAL_STATUS_FIELD),
    ];
    let mut values = readings.map(|_| String::new());
    for ((item, field), value) in readings.into_iter().zip(&mut values) {
        let Some(reading) = fetch_lightstreamer_snapshot(&client, LIGHTSTREAMER_URL, item, field)
            .await
            .with_context(|| {
                format!("failed to fetch Lightstreamer snapshot for {item}/{field}")
            })?
        else {
            return Ok(None);
        };
        *value = reading;
    }
    let [
        tank_raw,
        processor_raw,
        waste_water_raw,
        clean_water_raw,
        signal_raw,
    ] = values;

    let tank_percentage = tank_raw
        .parse::<f64>()
        .with_context(|| format!("invalid urine tank percentage: {tank_raw}"))?;
    let waste_water_percentage = waste_water_raw
        .parse::<f64>()
        .with_context(|| format!("invalid waste water percentage: {waste_water_raw}"))?;
    let clean_water_percentage = clean_water_raw
        .parse::<f64>()
        .with_context(|| format!("invalid clean water percentage: {clean_water_raw}"))?;

    Ok(Some(IssUrineTelemetry {
        tank_percentage,
        waste_water_percentage,
        clean_water_percentage,
        processor_status: processor_status_label(&processor_raw),
        signal_acquired: signal_raw == SIGNAL_OK_STATUS_CLASS,
    }))
}

async fn fetch_lightstreamer_snapshot(
    client: &Client,
    base_url: &str,
    item: &str,
    field: &str,
) -> Result<Option<String>> {
    let body = format!(
        "LS_user=&LS_adapter_set={LIGHTSTREAMER_ADAPTER_SET}&LS_cid={LIGHTSTREAMER_CLIENT_ID}&LS_op=add&LS_subId=1&LS_group={item}&LS_schema={field}&LS_mode=MERGE&LS_snapshot=true&LS_polling=true&LS_polling_millis=0"
    );

    let payload = request_poll(client, base_url, "create_session", body).await?;
    if let Some(value) =
        parse_lightstreamer_poll(&payload).context("invalid create-session response")?
    {
        return Ok(Some(value));
    }

    let session_id = payload
        .lines()
        .find_map(|line| line.strip_prefix("CONOK,"))
        .and_then(|line| line.split_once(','))
        .map(|(id, _)| id)
        .filter(|id| !id.is_empty())
        .context("missing or malformed CONOK in create-session response")?;

    // LS_idle_millis, not LS_polling_millis, lets the server wait for an update.
    let bind_body =
        format!("LS_session={session_id}&LS_polling=true&LS_polling_millis=0&LS_idle_millis=5000");
    let bind_payload = request_poll(client, base_url, "bind_session", bind_body).await?;
    let value = parse_lightstreamer_poll(&bind_payload).context("invalid bind response")?;
    if value.is_none()
        && !payload
            .lines()
            .chain(bind_payload.lines())
            .any(|line| line == "SUBOK,1,1,1")
    {
        bail!("Lightstreamer did not acknowledge the snapshot subscription");
    }
    Ok(value)
}

async fn request_poll(
    client: &Client,
    base_url: &str,
    endpoint: &str,
    body: String,
) -> Result<String> {
    client
        .post(format!("{base_url}/{endpoint}.txt?LS_protocol=TLCP-2.5.0"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded; charset=utf-8",
        )
        .body(body)
        .send()
        .await
        .with_context(|| format!("failed to send Lightstreamer {endpoint} request"))?
        .error_for_status()
        .with_context(|| format!("Lightstreamer {endpoint} request failed"))?
        .text()
        .await
        .with_context(|| format!("failed to read Lightstreamer {endpoint} response"))
}

fn parse_lightstreamer_poll(payload: &str) -> Result<Option<String>> {
    let mut value = None;
    let mut loop_received = false;
    for line in payload.lines() {
        let (kind, args) = line.split_once(',').unwrap_or((line, ""));
        match kind {
            "CONERR" | "END" | "ERROR" | "REQERR" => bail!("Lightstreamer returned {line}"),
            "U" if value.is_none() => {
                let raw = args
                    .strip_prefix("1,1,")
                    .map(str::trim)
                    .filter(|raw| !raw.is_empty() && !raw.contains(','))
                    .with_context(|| format!("malformed update line: {line}"))?;
                value = Some(raw.to_owned());
            }
            "LOOP" => {
                args.parse::<u64>()
                    .with_context(|| format!("malformed loop line: {line}"))?;
                loop_received = true;
            }
            _ => {}
        }
    }
    if value.is_none() && !loop_received {
        bail!("missing Lightstreamer update or LOOP directive");
    }
    Ok(value)
}

fn processor_status_label(raw_status: &str) -> String {
    match raw_status.parse::<u32>() {
        Ok(2) => "stopped".to_string(),
        Ok(4) => "shutdown".to_string(),
        Ok(8) => "maintenance".to_string(),
        Ok(16) => "operating".to_string(),
        Ok(32) => "standby".to_string(),
        Ok(64) => "idle".to_string(),
        Ok(128) => "initializing".to_string(),
        Ok(other) => format!("unknown ({other})"),
        Err(_) => format!("unknown ({raw_status})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const CREATE: &str = "CONOK,test-session,50000,0,*\r\nSUBOK,1,1,1\r\nLOOP,0\r\n";

    #[test]
    fn parses_update_line_value() {
        let payload = "CONOK,test-session,50000,0,*\r\nU,1,1,27.00\r\nLOOP,0\r\n";
        let value = parse_lightstreamer_poll(payload).unwrap();
        assert_eq!(value.as_deref(), Some("27.00"));
    }

    #[tokio::test]
    async fn empty_bind_is_unavailable_but_delayed_update_is_returned() {
        for (bind_response, expected) in [
            ("CONOK,test-session,50000,5000,*\r\nLOOP,0\r\n", None),
            (
                "CONOK,test-session,50000,5000,*\r\nU,1,1,27.00\r\nLOOP,0\r\n",
                Some("27.00"),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                for (path, response) in
                    [("create_session", CREATE), ("bind_session", bind_response)]
                {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    assert!(line.starts_with(&format!("POST /{path}.txt?")));
                    let mut length = 0;
                    loop {
                        line.clear();
                        assert!(socket.read_line(&mut line).await.unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(value) = line.strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    if path == "bind_session" {
                        let body = std::str::from_utf8(&body).unwrap();
                        assert!(
                            body.split('&')
                                .any(|param| param == "LS_session=test-session")
                        );
                        assert!(body.split('&').any(|param| param == "LS_idle_millis=5000"));
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                        response.len(),
                    );
                    socket
                        .get_mut()
                        .write_all(response.as_bytes())
                        .await
                        .unwrap();
                }
            });
            let client = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let value = fetch_lightstreamer_snapshot(&client, &endpoint, "NODE3000005", "Value")
                .await
                .unwrap();
            assert_eq!(value.as_deref(), expected);
            server.await.unwrap();
        }
    }

    #[test]
    fn rejects_protocol_errors_and_malformed_polls() {
        for payload in [
            "CONERR,1,Connection rejected\r\nLOOP,0\r\n",
            "REQERR,1,17,Invalid item\r\nLOOP,0\r\n",
            "END,41,Session expired\r\n",
            "U,1,1\r\nLOOP,0\r\n",
            "LOOP,invalid\r\n",
            "<html>unexpected response</html>",
        ] {
            assert!(parse_lightstreamer_poll(payload).is_err(), "{payload:?}");
        }
    }

    #[test]
    fn maps_processor_status_codes() {
        assert_eq!(processor_status_label("16"), "operating");
        assert_eq!(processor_status_label("32"), "standby");
        assert_eq!(processor_status_label("999"), "unknown (999)");
    }
}
