// Fullscreen triangle. Windows advanced-color capture uses linear scRGB, 1.0 = 80 nits.
struct Vertex {float4 pos:SV_Position; float2 uv:TEXCOORD;};
Vertex vs(uint i:SV_VertexID) {
    Vertex v;
    v.uv=float2((i<<1)&2,i&2);
    v.pos=float4(v.uv*float2(2,-2)+float2(-1,1),0,1);
    return v;
}
cbuffer Params: register(b0) {
    float4 mode; // capture space or display upscale ratio, stream PQ, paper white, output PQ
    float4 geometry; // source size, scale from visible frame to texture coordinates
    float4 cursor; // position + size in source pixels
};
Texture2D<float4> image: register(t0);
Texture2D<float4> auxiliary: register(t1);
SamplerState smp: register(s0);
static const float3 Y709=float3(.2126,.7152,.0722);
static const float3 Y2020=float3(.2627,.6780,.0593);
static const float3x3 To2020=float3x3(.627404,.329283,.043313,.069097,.919540,.011363,.016391,.088013,.895595);
static const float3x3 To709=float3x3(1.66049,-.58764,-.07285,-.12455,1.1329,-.00835,-.01815,-.10058,1.11873);
static const float m1=2610./16384.,m2=2523./32.,c1=3424./4096.,c2=2413./128.,c3=2392./128.;
float3 pq(float3 rgb) {
    float3 p=pow(saturate(rgb*(80./10000.)),m1);
    return pow((c1+c2*p)/(1+c3*p),m2);
}
float3 inversePq(float3 code){
    float3 p=pow(saturate(code),1./m2);
    return pow(max(0,p-c1)/max(1e-5,c2-c3*p),1./m1)*(10000./80.);
}
float3 linearToSrgb(float3 rgb) {
    float3 x=saturate(rgb);
    return lerp(12.92*x,1.055*pow(x,1./2.4)-.055,step(.0031308,x));
}
float3 sdr(float3 rgb) {
    rgb=max(rgb,0)/max(1,mode.z);
    float l=max(.0001,dot(Y709,rgb));
    // Preserve midtones and compress highlights smoothly above paper white.
    float k=max(l-.78,0);
    float mapped=min(l,.78)+.22*k/(k+.22);
    return linearToSrgb(rgb*(mapped/l));
}
float3 readRgb(float2 uv) {
    // Desktop Duplication returns unrotated storage. Keep cursor coordinates
    // in the visible desktop orientation and rotate only the desktop sample.
    float2 pixel=uv;
    if(geometry.z==1)pixel=float2(uv.y,1-uv.x);
    else if(geometry.z==2)pixel=1-uv;
    else if(geometry.z==3)pixel=float2(1-uv.y,uv.x);
    float3 rgb=image.SampleLevel(smp,pixel,0).rgb;
    float2 pos=uv*geometry.xy-cursor.xy;
    [branch]if(all(pos>=0)&&all(pos<cursor.zw)){
        float4 icon=auxiliary.Load(int3(int2(pos),0));
        float3 ink=mode.x>.5?pow(max(icon.rgb,0),2.2)*mode.z:icon.rgb;
        rgb=rgb*(1-icon.a)+ink; // premultiplied cursor
    }
    if(mode.x<.5)return rgb;
    if(mode.x>1.5)return linearToSrgb(rgb);
    return mode.y>.5?pq(mul(To2020,rgb)):sdr(rgb);
}
float luma(Vertex v):SV_Target {
    float y=dot(mode.y>.5?Y2020:Y709,readRgb(v.uv));
    return (16+219*y)*(mode.y>.5?256./65535.:1./255.);
}
float2 chroma(Vertex v):SV_Target {
    float3 rgb=readRgb(v.uv);
    float3 k=mode.y>.5?Y2020:Y709;
    float y=dot(k,rgb);
    float2 uv=(rgb.br-y)/(2*(1-k.br));
    return (128+224*uv)*(mode.y>.5?256./65535.:1./255.);
}
float4 colorFromYuv(float sampleY,float2 sampleUV) {
    float q=mode.y>.5?65535./256.:255.;
    float y=(sampleY*q-16)/219;
    float2 c=(sampleUV*q-128)/224;
    float3 k=mode.y>.5?Y2020:Y709;
    float3 rgb;
    rgb.rb=y+2*(1-k.rb)*c.yx;
    rgb.g=(y-dot(k.rb,rgb.rb))/k.g;
    if(mode.y>.5 && mode.w<.5)rgb=sdr(mul(To709,inversePq(rgb)));
    return float4(saturate(rgb),1);
}
float4 outputColor(float2 uv,float sampleY){
    return colorFromYuv(sampleY,auxiliary.SampleLevel(smp,uv,0).rg);
}
// Separable Catmull-Rom reconstruction of luma. Four gathers cover the
// 4x4 footprint. Keep chroma and color conversion on the same pass.
float4 cubicWeights(float t) {
    float s=1-t;
    return float4(-.5*t*s*s,1-t*t*(2.5-1.5*t),1-s*s*(2.5-1.5*s),-.5*s*t*t);
}
float resampleY(float2 uv, bool improve) {
    float2 p=uv*geometry.xy-.5;
    float2 base=floor(p);
    float2 phase=p-base;
    // Center each gather between its four texels. D3D returns BL, BR, TR, TL.
    float2 anchor=base/geometry.xy;
    float4 a=image.GatherRed(smp,anchor);
    float4 b=image.GatherRed(smp,anchor,int2(2,0));
    float4 c=image.GatherRed(smp,anchor,int2(0,2));
    float4 d=image.GatherRed(smp,anchor,int2(2,2));
    float4 wx=cubicWeights(phase.x);
    float4 rows=float4(dot(wx,float4(a.wz,b.wz)),dot(wx,float4(a.xy,b.xy)),
                       dot(wx,float4(c.wz,d.wz)),dot(wx,float4(c.xy,d.xy)));
    // Bound the result to the central 2x2 to avoid halos on text edges.
    float lo=min(min(a.y,b.x),min(c.z,d.w));
    float hi=max(max(a.y,b.x),max(c.z,d.w));
    float smoothY=clamp(dot(cubicWeights(phase.y),rows),lo,hi);
    // Straight high-contrast stems have a well-defined pixel footprint.
    // Use area coverage there. Reuse the outer ring to reject diagonal
    // stair steps, corners, noisy edges and continuously varying detail.
    float2 dx=float2(a.y-b.x,c.z-d.w);
    float2 dy=float2(a.y-c.z,b.x-d.w);
    float2 strength=abs(float2(dx.x+dx.y,dy.x+dy.y))*.5;
    strength-=2*float2(max(abs(dy.x),abs(dy.y)),max(abs(dx.x),abs(dx.y)));
    strength.x-=.7*dot(abs(dx-float2(a.z-b.w,c.y-d.x)),float2(1,1));
    strength.y-=.7*dot(abs(dy-float2(a.x-c.w,b.y-d.z)),float2(1,1));
    float blend=.75*smoothstep(.26,.48,max(strength.x,strength.y));
    if(improve) {
        // A compressed glyph can be a lighter stroke, a corner, or an
        // intersection. Test for two local levels rather than assuming a
        // black/white vertical edge. Smooth textures retain cubic filtering.
        float4 block=float4(a.y,b.x,c.z,d.w);
        float4 residual=min(block-lo,hi-block);
        float spread=hi-lo;
        float error=max(max(residual.x,residual.y),max(residual.z,residual.w));
        // A smooth wave can look exactly like a two-level edge in 2x2.
        // Reject that case using the already fetched outer samples.
        float4 sides=float4(a.x,b.y,c.w,d.z);
        float4 ends=float4(a.z,b.w,c.y,d.x);
        float4 outside=max(min(abs(sides-lo),abs(sides-hi)),min(abs(ends-lo),abs(ends-hi)));
        error=max(error,max(max(outside.x,outside.y),max(outside.z,outside.w)));
        float binary=1-smoothstep(.035*spread,.155*spread+.006,error);
        float straight=smoothstep(.03,.42,max(strength.x,strength.y));
        float edge=smoothstep(.12,.37,spread)*binary;
        blend=max(blend,edge*lerp(.20,.975,straight));
    }
    float2 f=saturate((phase-.5)*min(mode.x,1.65)+.5);
    float area=lerp(lerp(a.y,b.x,f.x),lerp(c.z,d.w,f.x),f.y);
    return lerp(smoothY,area,blend);
}
float4 display41(Vertex v):SV_Target {
    float2 uv=v.uv*geometry.zw;
    float y;
    [branch]if(mode.x>0)y=resampleY(uv,false);
    else y=image.SampleLevel(smp,uv,0).r;
    return outputColor(uv,y);
}
// Chroma is only 960x540 in a 1080p 4:2:0 frame. Reconstruct both
// components at their real sample centers, bounded to adjacent samples.
float2 sampleColor(float2 uv) {
    float2 scale=geometry.xy*.5;
    float2 p=uv*scale-.5;
    float2 phase=frac(p);
    float2 center=(floor(p)+.5)/scale;
    float2 a=auxiliary.SampleLevel(smp,center,0).rg;
    float2 b=auxiliary.SampleLevel(smp,center,0,int2(1,0)).rg;
    float2 c=auxiliary.SampleLevel(smp,center,0,int2(0,1)).rg;
    float2 d=auxiliary.SampleLevel(smp,center,0,int2(1,1)).rg;
    float2 spread=max(max(a,b),max(c,d))-min(min(a,b),min(c,d));
    float2 sharp=saturate((phase-.5)*min(1.75,mode.x*1.25)+.5);
    float2 f=lerp(phase,sharp,.72*smoothstep(.035,.23,max(spread.x,spread.y)));
    return lerp(lerp(a,b,f.x),lerp(c,d,f.x),f.y);
}
float4 display(Vertex v):SV_Target {
    float2 uv=v.uv*geometry.zw;
    [branch]if(mode.x>0) {
        float y=resampleY(uv,true);
        return colorFromYuv(y,sampleColor(uv));
    }
    return outputColor(uv,image.SampleLevel(smp,uv,0).r);
}
// Baseline compiled only in the isolated display comparison.
float4 display34(Vertex v):SV_Target {
    float2 uv=v.uv*geometry.zw;
    float sampleY=image.SampleLevel(smp,uv,0).r;
    [branch]if(mode.x>0){
        // Compensate only fractional interpolation. Preserve original
        // samples, flat fields and linear gradients. Avoid new extrema.
        float2 phase=frac(uv*geometry.xy-.5);
        float2 weight=phase*(1-phase)*min(.5,2*(mode.x-1));
        float l=image.SampleLevel(smp,uv,0,int2(-1,0)).r;
        float r=image.SampleLevel(smp,uv,0,int2(1,0)).r;
        float t=image.SampleLevel(smp,uv,0,int2(0,-1)).r;
        float b=image.SampleLevel(smp,uv,0,int2(0,1)).r;
        float residual=dot(2*sampleY-float2(l+r,t+b),weight);
        float lo=min(sampleY,min(min(l,r),min(t,b)));
        float hi=max(sampleY,max(max(l,r),max(t,b)));
        sampleY=clamp(sampleY+clamp(residual,-.055,.055),lo,hi);
    }
    return outputColor(uv,sampleY);
}
float4 bars(Vertex v):SV_Target{
    // Generated offscreen test: thin edges and texture, stop, then pan.
    if(geometry.w==6) {
        float t=max(mode.w*120.-36.,0.);
        float2 p=floor(v.uv*geometry.xy);
        p+=float2(floor(14.*t),floor(52.*sin(t*.12)));
        float2 g=frac(p/float2(83.,49.));
        float checker=frac(dot(floor(p/float2(83.,49.)),float2(.37,.59)));
        float stripe=step(.95,g.x)+step(.96,g.y);
        float grain=frac(sin(dot(floor(p/3.),float2(.761,1.813)))*42.);
        float l=.11+.41*checker+.25*stripe+.18*grain;
        if(v.uv.y<.23) l=.06+.86*step(.55,frac(dot(floor(p/float2(2.,9.)),float2(.451,.71))))*step(.38,g.y);
        return float4(l,l,l,1);
    }
    if(geometry.z==1)v.uv=float2(1-v.uv.y,v.uv.x);
    else if(geometry.z==2)v.uv=1-v.uv;
    else if(geometry.z==3)v.uv=float2(v.uv.y,1-v.uv.x);
    float3 rgb=float3(v.uv.x,0.4+v.uv.y*.5,.28);
    float wave=frac(v.uv.x*8+mode.w);
    rgb=lerp(rgb,rgb.brg,step(.6,wave)*.28);
    if(v.uv.y>.8)rgb=floor(v.uv.x*8)/7.;
    if(mode.x>.5)rgb=pow(max(rgb,0),2.2)*8;
    return float4(rgb,1);
}
