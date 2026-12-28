//! Renames a device of a simulated BlueZ on a D-Bus of its own.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

use catplay_bt::{BluezManager, PairedDevice};
use dbus::{MethodErr, arg::PropMap, channel::MatchingReceiver, message::MatchRule};
use dbus_crossroads::Crossroads;
use macaddr::MacAddr6;

const MAC: MacAddr6 = MacAddr6::new(2, 0, 0, 0, 0, 1);
const DEVICE: &str = "/org/bluez/hci0/dev_02_00_00_00_00_01";

struct Bus(Child);

impl Bus {
    /// Takes the place of the system bus in this process.
    fn start() -> Self {
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is needed for this test");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        // The only test in this process, and nothing else runs yet
        unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", address.trim()) };
        Self(daemon)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Like device.c of BlueZ, the alias falls back to the name.
#[derive(Clone, Default)]
struct Device {
    alias: Arc<Mutex<Option<String>>>,
}

impl Device {
    const NAME: &str = "iPhone";

    fn alias(&self) -> String {
        let alias = self.alias.lock().unwrap().clone();
        alias.unwrap_or_else(|| Self::NAME.into())
    }

    async fn serve(self) -> Arc<dbus::nonblock::SyncConnection> {
        let (resource, conn) = dbus_tokio::connection::new_system_sync().unwrap();
        tokio::spawn(async move { panic!("lost the bus: {}", resource.await) });
        conn.request_name("org.bluez", false, true, false)
            .await
            .unwrap();

        let mut cr = Crossroads::new();
        let device = cr.register("org.bluez.Device1", |builder| {
            builder
                .property("Alias")
                .get(|_, device: &mut Self| Ok(device.alias()))
                .set(|_, device: &mut Self, alias: String| {
                    *device.alias.lock().unwrap() = (!alias.is_empty()).then_some(alias);
                    Ok(None)
                });
        });
        cr.insert(DEVICE, &[device], self.clone());
        let manager = cr.register("org.freedesktop.DBus.ObjectManager", |builder| {
            builder.method("GetManagedObjects", (), ("objects",), |_, device: &mut Self, ()| {
                let mut properties = PropMap::new();
                properties.insert("Name".into(), dbus::arg::Variant(Box::new(Self::NAME.to_string())));
                properties.insert("Alias".into(), dbus::arg::Variant(Box::new(device.alias())));
                properties.insert("Paired".into(), dbus::arg::Variant(Box::new(true)));
                let interfaces = HashMap::from([("org.bluez.Device1".to_string(), properties)]);
                Ok::<_, MethodErr>((HashMap::from([(dbus::Path::from(DEVICE), interfaces)]),))
            });
        });
        cr.insert("/", &[manager], self);
        conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |message, conn| {
                cr.handle_message(message, conn).unwrap();
                true
            }),
        );
        conn
    }
}

#[tokio::test]
async fn device_is_renamed_and_goes_back_to_its_own_name() {
    let _bus = Bus::start();
    let device = Device::default();
    let _conn = device.clone().serve().await;
    let mgr = BluezManager::new();
    let listed = async || mgr.list_paired_devices("hci0").await.unwrap();
    let expected = |name: &str| PairedDevice {
        mac: MAC,
        name: name.into(),
        bluetooth_name: Some(Device::NAME.into()),
        connected: false,
    };

    assert_eq!(listed().await, [expected("iPhone")]);
    assert_eq!(listed().await[0].alias(), None);

    mgr.set_device_alias("hci0", MAC, "Work iPhone")
        .await
        .unwrap();
    assert_eq!(listed().await, [expected("Work iPhone")]);
    assert_eq!(listed().await[0].alias(), Some("Work iPhone"));

    mgr.set_device_alias("hci0", MAC, "").await.unwrap();
    assert_eq!(*device.alias.lock().unwrap(), None);
    assert_eq!(listed().await[0].alias(), None);

    let unknown = MacAddr6::new(2, 0, 0, 0, 0, 9);
    assert!(
        mgr.set_device_alias("hci0", unknown, "Work iPhone")
            .await
            .is_err()
    );
}
