// Same loop geometry as the Win32 wordmark, sampled at Windows icon sizes.
fn pixel(x:f64,y:f64)->[f64;4] {
    let dx=(x.abs()-0.214).max(0.);
    let dy=(y.abs()-0.214).max(0.);
    if dx.hypot(dy)>0.241{return [0.;4]}
    let shade=(x+y+1.)*0.5;
    let mut color=[65.+shade*21.,87.+shade*22.,241.+shade*14.,255.];
    let x=x*1.03;
    for (offset,side,tint) in [(-0.117,1.,[247.,255.,253.,255.]),(0.117,-1.,[175.,211.,255.,255.])]{
        let a=(x-offset)*side;
        let r=a.hypot(y-side*0.037);
        if (r-0.189).abs()<0.042 && (a<y.abs()*0.96 || (a-y.abs()*0.96).hypot(r-0.189)<0.042){color=tint}
    }
    let t=((x-y)*0.5).clamp(-0.097,0.097);
    if (x-t).hypot(y+t)<0.042{color=[175.,211.,255.,255.];}
    color
}
pub fn generate(){
    let sizes=[16usize,24,32,48,64,128,256];
    let mut file=vec![0,0,1,0,sizes.len()as u8,0];file.resize(6+16*sizes.len(),0);
    for (i,n) in sizes.into_iter().enumerate(){
        let mut image=Vec::new();
        for val in [40,n as u32,(n*2)as u32,0x00200001,0,(n*n*4)as u32,0,0,0,0]{image.extend_from_slice(&val.to_le_bytes());}
        for v in (0..n).rev(){for u in 0..n{
            let mut sums=[0f64;4];
            for a in 0..6{for b in 0..6{
                let x=(u as f64+(a as f64+0.5)/6.)/n as f64-0.5;
                let y=(v as f64+(b as f64+0.5)/6.)/n as f64-0.5;
                let p=pixel(x,y);
                for j in 0..4{sums[j]+=p[j];}
            }}
            let alpha=sums[3]/36.;
            for j in [2,1,0]{image.push((sums[j]*255./sums[3].max(1.)).round()as u8);}
            image.push(alpha.round()as u8);
        }}
        image.resize(image.len()+n.div_ceil(32)*4*n,0);
        let offset=file.len()as u32;let idx=6+16*i;
        file[idx..idx+8].copy_from_slice(&[n as u8,n as u8,0,0,1,0,32,0]);
        file[idx+8..idx+12].copy_from_slice(&(image.len()as u32).to_le_bytes());
        file[idx+12..idx+16].copy_from_slice(&offset.to_le_bytes());
        file.extend_from_slice(&image);
    }
    let icon = "assets/connect.ico";
    if std::fs::read(icon).ok().as_deref() != Some(file.as_slice()) {
        std::fs::write(icon,file).unwrap();
    }
}
