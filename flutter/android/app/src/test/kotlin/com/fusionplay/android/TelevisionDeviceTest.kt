package com.fusionplay.android

import android.content.pm.ApplicationInfo
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TelevisionDeviceTest {
    @Test fun phonesAndTabletsNeverProbeTheReceiverEvenWithXiaomiBrand() {
        assertFalse(supportsXiaomiCastMode(false, "Xiaomi", "Redmi", "MiTV-AZFU0") {
            error("Non-TV must not probe the casting package")
        })
    }

    @Test fun unrelatedTvNeverProbesTheReceiver() {
        assertFalse(supportsXiaomiCastMode(true, "OEM", "Other", "Smart TV") {
            error("A large-screen device alone is not sufficient")
        })
    }

    @Test fun xiaomiTvWithoutEnabledSystemReceiverIsExcluded() {
        assertFalse(supportsXiaomiCastMode(true, "Xiaomi", "Mi", "Mi Box") { false })
    }

    @Test fun requiresAnEnabledSystemPackageOrItsSystemUpdate() {
        assertTrue(isEnabledSystemReceiver(true, ApplicationInfo.FLAG_SYSTEM))
        assertTrue(isEnabledSystemReceiver(true, ApplicationInfo.FLAG_UPDATED_SYSTEM_APP))
        assertFalse(isEnabledSystemReceiver(false, ApplicationInfo.FLAG_SYSTEM))
        assertFalse(isEnabledSystemReceiver(true, ApplicationInfo.FLAG_HAS_CODE))
    }

    @Test fun supportsMiTvModelEvenWhenTheManufacturerIsAnOem() {
        assertTrue(supportsXiaomiCastMode(true, "OEM", "unknown", "MiTV-AZFU0") { true })
        assertFalse(supportsXiaomiCastMode(true, "OEM", "unknown", "MiTV-AZFU0") { false })
    }

    @Test fun recognizesRedmiAndXiaomiTvWithRequiredComponent() {
        assertTrue(supportsXiaomiCastMode(true, "OEM", " Redmi ", "TV") { true })
        assertTrue(supportsXiaomiCastMode(true, "XIAOMI", "unknown", "Box") { true })
    }
}
