//! Shared builders for circuit-core integration tests.

#![allow(dead_code)]

use circuit_core::{
    Capacitor, Component, Diode, DiodePins, ElementId, GpioDirection, GpioPins, LayoutPosition,
    Mcu, McuGpio, Net, NetKind, Netlist, NetlistId, Probe, Resistance, Resistor, SchemaVersion,
    Switch, TwoTerminalPins, Voltage, VoltageSource, VoltageSourcePins,
};
use std::collections::BTreeMap;

pub fn eid(value: &str) -> ElementId {
    ElementId::new(value).expect("valid element id")
}

pub fn nid(value: &str) -> NetlistId {
    NetlistId::new(value).expect("valid netlist id")
}

pub fn resistor(id: &str, resistance: f64, a: &str, b: &str) -> Component {
    Component::Resistor(Resistor {
        id: eid(id),
        resistance: Resistance::new(resistance),
        pins: TwoTerminalPins {
            a: eid(a),
            b: eid(b),
        },
    })
}

pub fn capacitor(id: &str, capacitance: f64, a: &str, b: &str) -> Component {
    Component::Capacitor(Capacitor {
        id: eid(id),
        capacitance: circuit_core::Capacitance::new(capacitance),
        initial_voltage: None,
        pins: TwoTerminalPins {
            a: eid(a),
            b: eid(b),
        },
    })
}

pub fn voltage_source(id: &str, voltage: f64, pos: &str, neg: &str) -> Component {
    Component::VoltageSource(VoltageSource {
        id: eid(id),
        voltage: Voltage::new(voltage),
        pins: VoltageSourcePins {
            pos: eid(pos),
            neg: eid(neg),
        },
    })
}

pub fn switch(id: &str, closed: bool, on_resistance: Option<f64>, a: &str, b: &str) -> Component {
    Component::Switch(Switch {
        id: eid(id),
        closed,
        on_resistance: on_resistance.map(Resistance::new),
        off_resistance: None,
        pins: TwoTerminalPins {
            a: eid(a),
            b: eid(b),
        },
    })
}

pub fn diode(id: &str, model: Option<&str>, anode: &str, cathode: &str) -> Component {
    Component::Diode(Diode {
        id: eid(id),
        forward_voltage: None,
        model: model.map(str::to_owned),
        pins: DiodePins {
            anode: eid(anode),
            cathode: eid(cathode),
        },
    })
}

pub fn gpio(id: &str, mcu: &str, pin: &str, direction: GpioDirection, pad: &str) -> Component {
    Component::McuGpio(McuGpio {
        id: eid(id),
        mcu: mcu.to_owned(),
        pin: pin.to_owned(),
        direction,
        logic_voltage: None,
        pins: GpioPins { pad: eid(pad) },
    })
}

pub fn net(id: &str, kind: NetKind, voltage: Option<f64>) -> Net {
    Net {
        id: eid(id),
        kind,
        voltage: voltage.map(Voltage::new),
    }
}

pub fn net_voltage_probe(id: &str, net: &str) -> Probe {
    Probe::NetVoltage {
        id: eid(id),
        net: eid(net),
    }
}

pub fn gpio_level_probe(id: &str, component: &str) -> Probe {
    Probe::GpioLevel {
        id: eid(id),
        component: eid(component),
    }
}

pub fn current_probe(id: &str, component: &str) -> Probe {
    Probe::Current {
        id: eid(id),
        component: eid(component),
    }
}

pub fn mcu() -> Mcu {
    Mcu {
        id: eid("mcu1"),
        chip: "stm32f401".to_owned(),
        core_clock_hz: 84_000_000,
    }
}

pub fn base_netlist(components: Vec<Component>, nets: Vec<Net>, probes: Vec<Probe>) -> Netlist {
    Netlist {
        schema_version: SchemaVersion::V1_0,
        id: nid("test-netlist"),
        title: None,
        mcu: Some(mcu()),
        components,
        nets,
        probes,
        layout: None,
    }
}

pub fn layout_entry(x: f64, y: f64) -> BTreeMap<ElementId, LayoutPosition> {
    BTreeMap::from([(
        eid("R1"),
        LayoutPosition {
            x,
            y,
            rotation: None,
        },
    )])
}
