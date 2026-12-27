#![cfg(target_os = "linux")]

use std::{borrow::Cow, collections::HashMap, ops::Deref, path::Path, sync::{Arc, Mutex}, time::Duration};

use birb_vision_core::{anyhow::{self, anyhow}, context::{DeviceInfo, DeviceInfoEntry, VisionContext}, CameraDevice, DeviceResult, EnumEntry, EnumProperty, EnumState, FlatSample, FlatSampleLayout, FourCC, ImageSampleBuffer, Node, NodeId, Property, PropertyState, PropertyValue, Sample, SampleType, StreamEvent};
use v4l::{io::traits::CaptureStream, video::Capture, Control, Device};

use birb_vision_core::DeviceError::*;
mod control_compat;

pub struct V4lDevice {
    info: Arc<DeviceInfo>,
    dev: Mutex<Device>,
    current_format: Arc<Mutex<v4l::Format>>,

    callback: Arc<Mutex<Box<dyn Fn(StreamEvent) + Send + Sync>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    stream: Mutex<Option<Arc<Mutex<v4l::io::mmap::Stream<'static>>>>>,

    // TODO I'm not sure if Device is actually Send and Sync
    // (even though `v4l::Device` struct is). I'm just going to
    // assume it is not for now, better safe than sorry.
    //_marker: *mut (),

    properties: HashMap<NodeId, Node>,
    controls: HashMap<u32, v4l::control::Description>,
    all_properties: Vec<NodeId>,
}

impl V4lDevice {
    pub fn from_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let node = v4l::context::enum_devices()
            .into_iter()
            .find(|node| node.path() == path.as_ref());

        let info = node_to_info(&node.unwrap());

        let dev = Device::with_path(path)?;

        let format = dev.format().unwrap();
        //dev.set_format(&Format::new(format.width, format.height, V4lFourCC::new(b"YUYV"))).unwrap();

        let mut all_properties = Vec::new();

        let mut properties = HashMap::new();

        // format node
        {
            let mut property = EnumProperty::new("video-format");
            property.display_name = "Video Format".into();
            property.description = Some("The video format of the camera".into());
            let formats = dev.enum_formats()?;
            for format in formats {
                let entry = EnumEntry {
                    discriminant: format.index as _,
                    name: format.fourcc.to_string().into(),
                    help: Some(format.description.into()),
                };
                property.entries.to_mut().push(entry);
            }

            let property = Property::Enum(property);
            let node: Node = property.into();
            all_properties.push(node.id.clone());
            properties.insert(node.id.clone(), node);
        }

        let mut controls = HashMap::new();
        for control in dev.query_controls()? {
            let Some(node) = control_compat::parse(&control) else {
                continue;
            };
            controls.insert(control.id, control);
            all_properties.push(node.id.clone());
            let prev = properties.insert(node.id.clone(), node);
            if let Some(_) = prev {
                // TODO handle error
                todo!();
            }
        }

        Ok(Self {
            info: Arc::new(info),
            dev: Mutex::new(dev),
            current_format: Arc::new(Mutex::new(format)),
            thread: Mutex::new(None),
            callback: Arc::new(Mutex::new(Box::new(|_| {}))),
            stream: Mutex::new(None),
            //_marker: std::ptr::null_mut(),
            properties,
            controls,
            all_properties,
        })
    }
}

impl CameraDevice for V4lDevice {
    fn get_device_info(&self) -> DeviceResult<DeviceInfo> {
        Ok(self.info.deref().clone())
    }

    fn all_properties(&self) -> DeviceResult<Vec<Node>> {
        Ok(self
            .properties
            .iter()
            .map(|(_, v)| v.clone())
            .collect()
        )
    }

    fn root_properties(&self) -> DeviceResult<Vec<NodeId>> {
        Ok(self.all_properties.clone())
    }

    fn read_property(&self, id: &NodeId) -> DeviceResult<PropertyState> {
        let node = self.properties.get(id).ok_or(anyhow!("Control {id:?} not found"))?;

        if id.as_str() == Some("video-format") {
            let format = self.current_format.lock().unwrap();
            let formats = self.dev.lock().unwrap().enum_formats()?;
            log::trace!("{:?}", formats);
            return Ok(PropertyState::Enum(EnumState {
                current: formats.iter().find(|f| f.fourcc == format.fourcc).map(|d| d.index).unwrap() as _,
                support: formats.iter().map(|f| f.index as _).collect(),
            }));
        }

        // read the value from the device
        let control_id = *id.as_i32().ok_or(InvalidNodeId)? as u32;
        let description = self.controls.get(&control_id).ok_or(InvalidNodeId)?;
        let value = self.dev
            .lock().unwrap()
            .control(description)?
            .value;

        control_compat::node_value_to_property_state(node, value)
    }

    fn write_property(&self, id: &NodeId, value: PropertyValue) -> DeviceResult {
        if id.as_str() == Some("video-format") {
            log::trace!("Setting video format");
            let PropertyValue::Enum(value) = value else {
                return Err(InvalidParameter.into());
            };
            let formats = self.dev.lock().unwrap().enum_formats()?;
            let format = formats.iter().find(|f| f.index == value as u32).ok_or(InvalidParameter)?;
            let current_format = self.current_format.lock().unwrap().clone();
            let format = v4l::Format::new(current_format.width, current_format.height, format.fourcc);
            let format = self.dev.lock().unwrap().set_format(&format)?;
            *self.current_format.lock().unwrap() = format;
            return Ok(());
        }

        self.dev.lock().unwrap().set_control(Control {
            id: *id.as_i32().ok_or(InvalidNodeId)? as _,
            value: control_compat::property_value_to_v4l(value)?,
        })?;

        Ok(())
    }

    fn is_grabbing(&self) -> DeviceResult<bool> {
        Ok(self.stream.lock().unwrap().is_some())
    }

    fn start_grabbing(&self) -> DeviceResult {
        if self.stream.lock().unwrap().is_some() { // TODO also check thread, maybe wait if necessary (only one none)?
            return Ok(());
        }

        let mut dev = self.dev.lock().unwrap();

        let mut s = v4l::io::mmap::Stream::with_buffers(&mut dev, v4l::buffer::Type::VideoCapture, 4)?;
        s.set_timeout(Duration::from_secs(2));

        

        let stream = Arc::new(Mutex::new(s));

        let j = std::thread::spawn({
            let stream = Arc::downgrade(&stream);
            let callback = self.callback.clone();
            let format = self.current_format.clone();
            move || while let Some(stream) = stream.upgrade() {
                let mut stream = stream.lock().unwrap();
                let Ok((data, _meta)) = stream.next() else {
                    break;
                };
                let format = format.lock().unwrap().clone();

                // TODO use the stride!!!
                let layout = FlatSampleLayout {
                    offset: 0,
                    sample_type: SampleType::FourCC(FourCC(format.fourcc.repr)),
                    width: format.width,
                    height: format.height,
                    stride: format.stride as _,
                    row_major: true,
                };
                let sample = FlatSample {
                    buffer: ImageSampleBuffer::Cow(Cow::Borrowed(data)),
                    layout,
                };
                let event = StreamEvent::Sample(Ok(Sample::ImageSample(sample)));
                callback.lock().unwrap()(event);
            }
        });

        self.stream.lock().unwrap().replace(stream);
        self.thread.lock().unwrap().replace(j);

        Ok(())
    }
    fn stop_grabbing(&self) -> DeviceResult {
        self.stream.lock().unwrap().take();
        if let Some(j) = self.thread.lock().unwrap().take() {
            j.join().unwrap();
        }
        Ok(())
    }

    fn grab(&self) -> DeviceResult<()> {
        // TODO
        Ok(())
    }

    fn flush(&self) -> DeviceResult {
        // TODO
        Ok(())
    }

    fn set_stream_callback(&self, f: Box<dyn Fn(StreamEvent) + Send + Sync>) -> DeviceResult {
        *self.callback.lock().unwrap() = f;
        Ok(())
    }
}

pub struct V4lContext;

impl V4lContext {
    pub fn new() -> Self {
        Self
    }
}

impl VisionContext for V4lContext {
    fn available_transport_layers(&self) -> Vec<String> {
        vec![]
    }

    fn enumerate(&self, _transport_layers: &[String]) -> anyhow::Result<Vec<DeviceInfo>> {
        Ok(
            v4l::context::enum_devices()
                .into_iter()
                .filter(|node| Device::with_path(node.path()).map(|dev| dev.format().is_ok()).unwrap_or(false))
                .map(|node| node_to_info(&node))
                .collect()
            )
    }

    fn create(&self, info: &DeviceInfo) -> anyhow::Result<Option<Box<dyn CameraDevice>>> {
        for node in v4l::context::enum_devices() {
            if node.path().to_string_lossy() == info.other.get("path").unwrap().value.as_str() && node.name() == Some(info.display_name.to_string()) {
                return Ok(Some(Box::new(V4lDevice::from_path(node.path())?)));
            }
        }
        Ok(None)
    }
}

fn node_to_info(node: &v4l::context::Node) -> DeviceInfo {
    let path = node.path().to_string_lossy().to_string();
    let mut info = DeviceInfo::new();
    info.display_name = path.clone();
    info.other.insert("path".into(), DeviceInfoEntry::new("Path", path));
    if let Some(display_name) = node.name() {
        info.display_name = display_name.to_string();
    }
    info
}
