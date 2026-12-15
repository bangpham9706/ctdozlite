#![allow(dead_code)]
include!("../src/lib.rs");

mod tests {
    use super::*;
    use nokhwa::utils::Resolution;

    fn frame_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &RawFrame {
                width: 2,
                height: 1,
                rgb: vec![1, 2, 3, 4, 5, 6],
            },
        )
        .unwrap();
        bytes
    }

    #[test]
    fn reads_rgb_frame_when_header_is_valid() {
        let frame = read_frame(&mut frame_bytes().as_slice()).unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgb, [1, 2, 3, 4, 5, 6]);
    }

    /// Exercise both truncated reads and corrupt version or size fields.
    #[test]
    fn rejects_frame_when_header_or_payload_is_invalid() {
        for len in [0, 7, 19, 20, 25] {
            assert!(read_frame(&mut &frame_bytes()[..len]).is_err());
        }
        for (offset, value) in [(0, 0), (7, b'2'), (8, 0), (16, 255)] {
            let mut bytes = frame_bytes();
            bytes[offset] = value;
            assert!(read_frame(&mut bytes.as_slice()).is_err());
        }
    }

    struct HeaderOnlyReader {
        bytes: Vec<u8>,
        position: usize,
        payload_reads: usize,
    }

    impl Read for HeaderOnlyReader {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if self.position >= self.bytes.len() {
                self.payload_reads += 1;
                return Ok(0);
            }
            let available = &self.bytes[self.position..];
            let length = available.len().min(output.len());
            output[..length].copy_from_slice(&available[..length]);
            self.position += length;
            Ok(length)
        }
    }

    #[test]
    fn rejects_oversized_dimensions_before_reading_payload() {
        let mut bytes = frame_bytes();
        bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut reader = HeaderOnlyReader {
            bytes,
            position: 0,
            payload_reads: 0,
        };
        assert!(read_frame(&mut reader).is_err());
        assert_eq!(reader.payload_reads, 0);
        assert!(rgb_len(MAX_WIDTH, MAX_HEIGHT).is_ok());
        assert!(rgb_len(MAX_WIDTH + 1, 1).is_err());
        assert!(rgb_len(1, MAX_HEIGHT + 1).is_err());
    }

    #[test]
    fn coalesces_frames_when_consumer_is_slow() {
        let mut bytes = frame_bytes();
        let mut second = frame_bytes();
        *second.last_mut().unwrap() = 99;
        bytes.extend(second);
        let mailbox: Mailbox = Arc::default();
        read_frames(bytes.as_slice(), Arc::clone(&mailbox));
        let mut slot = mailbox.0.lock().unwrap();
        assert_eq!(slot.latest.take().unwrap().rgb.last(), Some(&99));
        assert!(slot.error.is_some());
    }

    #[test]
    fn resolves_exact_ids_when_names_are_duplicated() {
        let devices = vec![
            CameraDevice {
                id: "nokhwa:index:0".into(),
                label: "USB Camera".into(),
            },
            CameraDevice {
                id: "nokhwa:index:1".into(),
                label: "USB Camera".into(),
            },
        ];
        assert_eq!(
            resolve_device(&devices, "nokhwa:index:1").unwrap(),
            "nokhwa:index:1"
        );
        assert_eq!(resolve_device(&devices, "").unwrap(), "nokhwa:index:0");
        assert!(resolve_device(&devices, "USB Camera").is_err());
        assert!(resolve_device(&devices, "missing").is_err());
        assert!(resolve_device(&[], "").is_err());
    }

    #[test]
    fn preserves_string_native_indices_without_shell_parsing() {
        let index = CameraIndex::String("/dev/video2; $camera with spaces".into());
        assert_eq!(parse_index(&index_key(&index)).unwrap(), index);
        assert!(parse_index("camera-name").is_err());
        assert!(parse_index("nokhwa:index:-1").is_err());
        assert!(parse_index("nokhwa:string:\0").is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn keys_windows_devices_by_symbolic_link() {
        let symlink = r"\\?\usb#vid_1234&pid_5678#camera";
        let info = nokhwa::utils::CameraInfo::new(
            "Camera",
            "MediaFoundation Camera",
            symlink,
            CameraIndex::Index(0),
        );
        assert_eq!(device_key(&info), format!("nokhwa:string:{symlink}"));
        assert!(matches!(
            parse_index(&device_key(&info)),
            Ok(CameraIndex::String(_))
        ));
        let indexed = nokhwa::utils::CameraInfo::new(
            "Camera",
            "MediaFoundation Camera",
            "",
            CameraIndex::Index(3),
        );
        assert_eq!(device_key(&indexed), "nokhwa:index:3");
    }

    #[test]
    fn bounds_device_json_and_count() {
        assert!(parse_devices(&vec![b' '; MAX_LIST_BYTES + 1]).is_err());
        let devices = (0..=MAX_DEVICES)
            .map(|index| CameraDevice {
                id: format!("nokhwa:index:{index}"),
                label: "Camera".into(),
            })
            .collect::<Vec<_>>();
        assert!(parse_devices(&serde_json::to_vec(&devices).unwrap()).is_err());
        let duplicate = vec![devices[0].clone(), devices[0].clone()];
        assert!(parse_devices(&serde_json::to_vec(&duplicate).unwrap()).is_err());
    }

    #[test]
    fn negotiates_nearest_supported_native_format() {
        let formats = [
            CameraFormat::new_from(4000, 3000, FrameFormat::MJPEG, 30),
            CameraFormat::new_from(1280, 720, FrameFormat::NV12, 30),
            CameraFormat::new_from(640, 480, FrameFormat::YUYV, 30),
            CameraFormat::new_from(640, 480, FrameFormat::MJPEG, 15),
        ];
        assert_eq!(nearest_format(formats).unwrap(), formats[3]);
        assert!(nearest_format([formats[0]]).is_err());
    }

    #[test]
    fn selects_usable_color_mode_when_gray_has_closer_frame_rate() {
        let gray = CameraFormat::new_from(640, 480, FrameFormat::GRAY, 15);
        let yuyv = CameraFormat::new_from(640, 480, FrameFormat::YUYV, 30);
        assert_eq!(nearest_format([gray, yuyv]).unwrap(), yuyv);
        assert!(nearest_format([gray]).is_err());
    }

    /// V4L2 frame intervals are periods; only rates representable as whole
    /// frames may reach the exact-mode constructor. 2/15 s (7.5 fps) cannot.
    #[test]
    fn converts_interval_periods_only_when_exactly_representable() {
        assert_eq!(exact_fps(1, 30), Some(30));
        assert_eq!(exact_fps(1, 1), Some(1));
        assert_eq!(exact_fps(2, 15), None);
        assert_eq!(exact_fps(0, 30), None);
    }

    /// 1/30 s .. 1/5 s in 1/30 s steps includes exactly 1/15 s (15 fps), and a
    /// range whose only period cannot be represented yields no modes.
    #[test]
    fn ranks_stepwise_intervals_near_the_capture_cadence() {
        let rates = stepwise_fps(1, 30, 1, 5, 1, 30);
        assert!(rates.contains(&30));
        assert!(rates.contains(&15));
        assert!(!rates.contains(&7));
        assert!(stepwise_fps(2, 15, 2, 15, 1, 30).is_empty());
    }

    /// A target between steps still contributes its nearest aligned candidates.
    #[test]
    fn considers_interior_stepwise_sizes_near_the_capture_target() {
        let values = stepwise_axis(320, 2560, 32, 640);
        assert!(values.contains(&320));
        assert!(values.contains(&640));
        assert!(values.contains(&2560));
        let aligned = stepwise_axis(320, 2560, 48, 640);
        assert!(aligned.contains(&608));
        assert!(aligned.contains(&656));
        assert!(stepwise_axis(320, 2560, 0, 640).contains(&640));
        assert!(stepwise_axis(2560, 320, 32, 640).is_empty());
    }

    #[test]
    fn excludes_subsampled_modes_when_dimensions_cannot_be_decoded() {
        let odd_yuyv = CameraFormat::new_from(639, 480, FrameFormat::YUYV, 15);
        let odd_nv12_width = CameraFormat::new_from(639, 480, FrameFormat::NV12, 15);
        let odd_nv12_height = CameraFormat::new_from(640, 479, FrameFormat::NV12, 15);
        let bgr = CameraFormat::new_from(639, 479, FrameFormat::RAWBGR, 30);
        assert!(nearest_format([odd_yuyv]).is_err());
        assert!(nearest_format([odd_nv12_width]).is_err());
        assert!(nearest_format([odd_nv12_height]).is_err());
        assert_eq!(
            nearest_format([odd_yuyv, odd_nv12_height, bgr]).unwrap(),
            bgr
        );
        let odd_height_yuyv = CameraFormat::new_from(640, 479, FrameFormat::YUYV, 15);
        assert_eq!(nearest_format([odd_height_yuyv]).unwrap(), odd_height_yuyv);
    }

    #[test]
    fn decodes_native_rgb_yuyv_and_nv12_without_external_tools() {
        let raw = nokhwa::Buffer::new(
            Resolution::new(2, 1),
            &[1, 2, 3, 4, 5, 6],
            FrameFormat::RAWRGB,
        );
        assert_eq!(decode_rgb(&raw).unwrap().rgb, [1, 2, 3, 4, 5, 6]);
        let bgr = nokhwa::Buffer::new(
            Resolution::new(2, 1),
            &[3, 2, 1, 6, 5, 4],
            FrameFormat::RAWBGR,
        );
        assert_eq!(decode_rgb(&bgr).unwrap().rgb, [1, 2, 3, 4, 5, 6]);
        let yuyv =
            nokhwa::Buffer::new(Resolution::new(2, 1), &[76, 85, 76, 255], FrameFormat::YUYV);
        assert_eq!(decode_rgb(&yuyv).unwrap().rgb, [255, 0, 0, 255, 0, 0]);
        let nv12 = nokhwa::Buffer::new(
            Resolution::new(2, 2),
            &[76, 76, 76, 76, 85, 255],
            FrameFormat::NV12,
        );
        assert_eq!(
            decode_rgb(&nv12).unwrap().rgb,
            [255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0]
        );
        let truncated = nokhwa::Buffer::new(Resolution::new(2, 2), &[16], FrameFormat::NV12);
        assert!(decode_rgb(&truncated).is_err());
    }

    /// Padded rows (a 2x1 YUYV whose 8-byte stride exceeds its 4-byte payload
    /// row, a 2x2 NV12 with an 8-byte stride) are stripped before decoding,
    /// while packed payloads still decode directly.
    #[test]
    fn removes_row_stride_before_decoding_native_frames() {
        let yuyv = nokhwa::Buffer::new(
            Resolution::new(2, 1),
            &[76, 85, 76, 255, 0, 0, 0, 0],
            FrameFormat::YUYV,
        );
        assert_eq!(decode_rgb(&yuyv).unwrap().rgb, [255, 0, 0, 255, 0, 0]);
        let data = [
            76, 76, 0, 0, 0, 0, 0, 0,
            76, 76, 0, 0, 0, 0, 0, 0,
            85, 255, 0, 0, 0, 0, 0, 0,
        ];
        let nv12 = nokhwa::Buffer::new(Resolution::new(2, 2), &data, FrameFormat::NV12);
        assert_eq!(
            decode_rgb(&nv12).unwrap().rgb,
            [255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0]
        );
        let packed =
            nokhwa::Buffer::new(Resolution::new(2, 1), &[76, 85, 76, 255], FrameFormat::YUYV);
        assert_eq!(decode_rgb(&packed).unwrap().rgb, [255, 0, 0, 255, 0, 0]);
    }

    #[test]
    fn decodes_jpeg_only_when_embedded_dimensions_match_native_frame() {
        let image = image::RgbImage::from_raw(2, 2, vec![128; 12]).unwrap();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image)
            .unwrap();
        let matching = nokhwa::Buffer::new(Resolution::new(2, 2), &jpeg, FrameFormat::MJPEG);
        assert_eq!(decode_rgb(&matching).unwrap().rgb.len(), 12);
        let mismatched = nokhwa::Buffer::new(Resolution::new(1, 1), &jpeg, FrameFormat::MJPEG);
        assert!(decode_rgb(&mismatched).is_err());
    }

    #[test]
    fn leaves_normal_startup_untouched() {
        assert!(!run_helper_if_requested(&["app".into(), "--gui".into()]).unwrap());
        assert!(
            run_helper_if_requested(&["app".into(), LIST_FLAG.into(), "extra".into()]).is_err()
        );
        assert!(run_helper_if_requested(&["app".into(), CAPTURE_FLAG.into()]).is_err());
    }

    struct FlushRecorder {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl Write for FlushRecorder {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    /// The helper may call `process::exit` immediately after writing, so the
    /// list must reach stdout (and be flushed) before the command returns.
    #[test]
    fn flushes_device_list_before_helper_exits() {
        let devices = vec![CameraDevice {
            id: "nokhwa:index:0".into(),
            label: "FaceTime HD Camera".into(),
        }];
        let mut writer = FlushRecorder {
            bytes: Vec::new(),
            flushes: 0,
        };
        write_devices(&mut writer, &devices).unwrap();
        assert_eq!(writer.flushes, 1);
        assert_eq!(
            serde_json::from_slice::<Vec<CameraDevice>>(&writer.bytes).unwrap(),
            devices
        );
    }

    #[test]
    fn rejects_oversized_device_list_before_writing() {
        let devices = vec![CameraDevice {
            id: "nokhwa:index:0".into(),
            label: "x".repeat(MAX_LIST_BYTES),
        }];
        let mut writer = FlushRecorder {
            bytes: Vec::new(),
            flushes: 0,
        };
        assert!(write_devices(&mut writer, &devices).is_err());
        assert!(writer.bytes.is_empty());
        assert_eq!(writer.flushes, 0);
    }

    /// Verify that stopping a blocked helper closes its stdout pipe and lets
    /// the reader thread finish within the shutdown budget. The re-executed
    /// test harness acts as the helper, and it owns the child before waiting so
    /// a readiness failure still kills and reaps it when this test panics.
    #[test]
    fn stops_and_reaps_blocked_helper_within_two_seconds() {
        const CHILD_ENV: &str = "CTDO_CAMERA_LIFECYCLE_TEST_CHILD";
        const READY_MARKER: &str = "CTDO_CAMERA_HELPER_READY";
        if std::env::var_os(CHILD_ENV).is_some() {
            let mut stdout = std::io::stdout();
            stdout.write_all(READY_MARKER.as_bytes()).unwrap();
            stdout.write_all(b"\n").unwrap();
            stdout.flush().unwrap();
            thread::sleep(Duration::from_secs(60));
            return;
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tests::stops_and_reaps_blocked_helper_within_two_seconds",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut process = CameraProcess {
            helper: HelperChild {
                child,
                reaped: false,
                diagnostics: None,
                diagnostic_text: None,
            },
            reader: None,
            mailbox: Arc::default(),
            stopped: false,
        };
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut stdout = stdout;
            let mut seen = Vec::new();
            let mut buffer = [0_u8; 256];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        seen.extend_from_slice(&buffer[..read]);
                        if seen
                            .windows(READY_MARKER.len())
                            .any(|window| window == READY_MARKER.as_bytes())
                        {
                            let _ = ready_tx.send(());
                            break;
                        }
                        if seen.len() > 64 * 1024 {
                            seen.drain(..32 * 1024);
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        process.reader = Some(reader);
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("helper did not signal readiness");
        let started = Instant::now();
        process.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(process.helper.reaped);
        assert!(process.reader.is_none());
        process.stop().unwrap();
    }
}
